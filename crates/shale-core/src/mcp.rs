//! Model Context Protocol (MCP) server configuration, tool specifications, and call records.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::CoreResult;
use crate::ids::ToolCallId;
use crate::mcp_credentials::{mask_args, mask_path};
use crate::outside_text::TextOrigin;
use crate::tool_media::{ToolImage, ToolOutputPart};

/// Placeholder substituted for redacted credential values in logs and URLs.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Separator between `server_id` and `tool_name` in canonical scoped tool keys.
pub const SCOPED_TOOL_KEY_SEPARATOR: &str = "::";

/// Builds the canonical `"{server_id}::{tool_name}"` key used to scope tool
/// permissions to a specific MCP server.
#[must_use]
pub fn scoped_tool_key(server_id: &str, tool_name: &str) -> String {
    format!("{server_id}{SCOPED_TOOL_KEY_SEPARATOR}{tool_name}")
}

/// Parses a canonical `"{server_id}::{tool_name}"` key into `(server_id, tool_name)`.
///
/// Rejects bare tool names (without `::`), empty segments, and ambiguous keys
/// containing more than one `::` separator.
#[must_use]
pub fn parse_scoped_tool_key(key: &str) -> Option<(&str, &str)> {
    let (server_id, tool_name) = key.split_once(SCOPED_TOOL_KEY_SEPARATOR)?;
    if server_id.is_empty() || tool_name.is_empty() || tool_name.contains(SCOPED_TOOL_KEY_SEPARATOR)
    {
        return None;
    }
    Some((server_id, tool_name))
}

/// Redacts embedded credentials (`userinfo@`), token-like path segments
/// (`/s/<secret>/mcp`), query strings (`?...`), and fragments (`#...`) from an
/// MCP endpoint URL while preserving scheme, host, port, and the rest of the
/// path for display and diagnostics.
///
/// This function never panics on malformed or non-ASCII inputs and is
/// idempotent (`redact_url(&redact_url(u)) == redact_url(u)`).
#[must_use]
pub fn redact_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Per RFC 3986, `#` begins the fragment and consumes everything after it,
    // including any `?` characters.
    let (before_fragment, has_fragment) = match trimmed.split_once('#') {
        Some((before, _)) => (before, true),
        None => (trimmed, false),
    };

    let (before_query, has_query) = match before_fragment.split_once('?') {
        Some((before, _)) => (before, true),
        None => (before_fragment, false),
    };

    let (prefix, rest) = if let Some(pos) = before_query.find("://")
        && !before_query[..pos].contains('/')
    {
        (&before_query[..pos + 3], &before_query[pos + 3..])
    } else if let Some(stripped) = before_query.strip_prefix("//") {
        ("//", stripped)
    } else {
        ("", before_query)
    };

    let path_start = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..path_start];
    let path = &rest[path_start..];

    let mut out = String::with_capacity(trimmed.len() + 32);
    out.push_str(prefix);
    if let Some(at_pos) = authority.rfind('@') {
        out.push_str(REDACTED_PLACEHOLDER);
        out.push('@');
        out.push_str(&authority[at_pos + 1..]);
    } else {
        out.push_str(authority);
    }
    out.push_str(&mask_path(path));

    if has_query {
        out.push('?');
        out.push_str(REDACTED_PLACEHOLDER);
    }
    if has_fragment {
        out.push('#');
        out.push_str(REDACTED_PLACEHOLDER);
    }
    out
}

/// Returns `url` without its query if that query is only the redaction marker
/// that [`redact_url`] leaves behind, or `None` for any other URL.
///
/// Such a URL says "a query is saved, but its value is not known here". The
/// marker must survive a round trip through an edit form, so that saving the
/// form keeps the saved query, but it must never be sent to a server.
#[must_use]
pub fn strip_redacted_query(url: &str) -> Option<&str> {
    url.strip_suffix(REDACTED_PLACEHOLDER)?.strip_suffix('?')
}

/// Transport configuration for connecting to an MCP server.
///
/// Environment variables, HTTP headers, credentials recognised in `args` (see
/// [`crate::mcp_credentials`]), and URL credentials, token-like path segments,
/// query, and fragment are redacted in [`Debug`] output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    /// Local child process communicating over JSON-RPC stdio.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Remote or local MCP server speaking Streamable HTTP / SSE.
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl McpTransport {
    /// Returns a UI- and event-safe copy with all environment variable values,
    /// HTTP header values, argument credentials, and URL
    /// credentials/path/query/fragment tokens stripped.
    ///
    /// Map keys are preserved with empty string values so UI views can still
    /// indicate which environment variables or headers are configured without
    /// ever holding plaintext secrets. A value that is only
    /// [`REDACTED_PLACEHOLDER`] stays, because it says that there is no value yet.
    #[must_use]
    pub fn redacted_for_ui(&self) -> Self {
        let names = |values: &BTreeMap<String, String>| {
            values
                .iter()
                .map(|(name, value)| {
                    let shown = if value == REDACTED_PLACEHOLDER {
                        REDACTED_PLACEHOLDER
                    } else {
                        ""
                    };
                    (name.clone(), shown.to_owned())
                })
                .collect()
        };
        match self {
            Self::Stdio { command, args, env } => Self::Stdio {
                command: command.clone(),
                args: mask_args(args),
                env: names(env),
            },
            Self::Http { url, headers } => Self::Http {
                url: redact_url(url),
                headers: names(headers),
            },
        }
    }

    /// Names every part that still is, or contains, [`REDACTED_PLACEHOLDER`], such as
    /// `argument 2`. The user has to enter them before the server can be used.
    #[must_use]
    pub fn missing_parts(&self) -> Vec<String> {
        let is_missing = |text: &str| text.contains(REDACTED_PLACEHOLDER);
        let names_without_value = |kind: &str, values: &BTreeMap<String, String>| {
            values
                .iter()
                .filter(|(_, value)| is_missing(value))
                .map(|(name, _)| format!("{kind} {name}"))
                .collect::<Vec<_>>()
        };
        let mut parts = Vec::new();
        match self {
            Self::Stdio { command, args, env } => {
                if is_missing(command) {
                    parts.push("the command".to_owned());
                }
                parts.extend(
                    args.iter()
                        .enumerate()
                        .filter(|(_, argument)| is_missing(argument))
                        .map(|(index, _)| format!("argument {}", index + 1)),
                );
                parts.extend(names_without_value("variable", env));
            }
            Self::Http { url, headers } => {
                if is_missing(url) {
                    parts.push("the address".to_owned());
                }
                parts.extend(names_without_value("header", headers));
            }
        }
        parts
    }

    /// Why a server with this transport must not be started or contacted yet, if parts of
    /// it are missing. It would otherwise get the marker as if it were the real value.
    #[must_use]
    pub fn missing_parts_reason(&self) -> Option<String> {
        /// Characters of the list of parts, because a server can have many.
        const MAX_LIST_LENGTH: usize = 500;
        let parts = self.missing_parts();
        // The query of an address is kept in the keychain, so it can also be missing because
        // the keychain is locked or has not answered yet.
        if let Self::Http { url, .. } = self
            && parts.len() == 1
            && strip_redacted_query(url).is_some_and(|base| !base.contains(REDACTED_PLACEHOLDER))
        {
            return Some(
                "The part of the address after the question mark is missing. If you have entered it before, Shale could not read it from the keychain, and it can be enough to unlock the keychain and restart Shale. Otherwise edit the server and enter the complete address."
                    .to_owned(),
            );
        }
        // So is a secret part of its path.
        let in_keychain = match self {
            Self::Http { url, .. } if url.contains(REDACTED_PLACEHOLDER) => {
                " If you have entered the address before, a part of it is missing from the keychain."
            }
            _ => "",
        };
        (!parts.is_empty()).then(|| {
            format!(
                "{REDACTED_PLACEHOLDER} stands for parts that Shale does not have. Edit the server and enter them first: {}.{in_keychain}",
                crate::library::short_list(&parts, MAX_LIST_LENGTH)
            )
        })
    }
}

impl fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { command, args, env } => {
                let redacted_env: BTreeMap<&str, &str> = env
                    .keys()
                    .map(|k| (k.as_str(), REDACTED_PLACEHOLDER))
                    .collect();
                f.debug_struct("Stdio")
                    .field("command", command)
                    .field("args", &mask_args(args))
                    .field("env", &redacted_env)
                    .finish()
            }
            Self::Http { url, headers } => {
                let redacted_url = redact_url(url);
                let redacted_headers: BTreeMap<&str, &str> = headers
                    .keys()
                    .map(|k| (k.as_str(), REDACTED_PLACEHOLDER))
                    .collect();
                f.debug_struct("Http")
                    .field("url", &redacted_url)
                    .field("headers", &redacted_headers)
                    .finish()
            }
        }
    }
}

/// Minimum configurable per-server MCP tool-call timeout in seconds.
pub const MIN_MCP_TOOL_TIMEOUT_SECS: u64 = 1;

/// Default per-server MCP tool-call timeout in seconds when unset.
pub const DEFAULT_MCP_TOOL_TIMEOUT_SECS: u64 = 60;

/// Maximum configurable per-server MCP tool-call timeout in seconds.
pub const MAX_MCP_TOOL_TIMEOUT_SECS: u64 = 600;

/// Configuration for a registered MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
    /// Optional per-server tool-call timeout override in seconds.
    ///
    /// When `None`, [`DEFAULT_MCP_TOOL_TIMEOUT_SECS`] (60s) is used. Effective
    /// values are clamped to
    /// `[MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS]`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "call_timeout_secs"
    )]
    pub tool_timeout_secs: Option<u64>,
}

impl McpServerConfig {
    /// Returns the effective per-call tool timeout in seconds, falling back to
    /// [`DEFAULT_MCP_TOOL_TIMEOUT_SECS`] and clamping into
    /// `[MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS]`.
    #[must_use]
    pub fn effective_tool_timeout_secs(&self) -> u64 {
        self.tool_timeout_secs
            .unwrap_or(DEFAULT_MCP_TOOL_TIMEOUT_SECS)
            .clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)
    }

    /// Returns a copy safe to emit over [`crate::CoreEvent::McpServersUpdated`]
    /// and retain in UI state: all stdio env values, argument credentials, HTTP
    /// header values, and URL credentials/path/query/fragment tokens are removed.
    #[must_use]
    pub fn redacted_for_ui(&self) -> Self {
        Self {
            id: self.id.clone(),
            name: self.name.clone(),
            transport: self.transport.redacted_for_ui(),
            enabled: self.enabled,
            tool_timeout_secs: self.tool_timeout_secs,
        }
    }
}

/// Live connection state of an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum McpServerStatus {
    Disconnected,
    Connecting,
    Connected { tool_count: usize },
    Error(String),
}

/// OAuth sign-in state of a remote MCP server. Never carries a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum McpAuthStatus {
    /// The server rejected an anonymous request, or the user signed out.
    SignInRequired,
    /// Waiting for the user to finish in the browser.
    SigningIn {
        /// Host whose page the browser opens, when it is not the host of the
        /// MCP server. The server chose it, so the user should see it.
        authorization_host: Option<String>,
    },
    SignedIn {
        /// Account name, when the authorization server disclosed one.
        account: Option<String>,
        /// Issuer identifier of the authorization server.
        issuer: String,
        /// The server asked for permissions the current sign-in lacks.
        needs_reauthorization: bool,
    },
}

/// Sign-in state reported for one remote MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerAuth {
    pub server_id: String,
    /// `None` until the server is known to use OAuth.
    pub status: Option<McpAuthStatus>,
    /// Client ID the user registered by hand, if any.
    pub client_id: Option<String>,
}

/// Which OAuth credentials of one MCP server exist in the secret store.
///
/// It holds no secret and is kept outside the secret store on purpose. While the
/// OS keychain is slow to answer, every entry in it looks absent. An index in
/// there would look empty, and writing it back would lose what it named.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpOAuthIndex {
    /// Authorization server whose tokens are in use.
    #[serde(default)]
    pub active_issuer: Option<String>,
    /// Every authorization server that may have entries.
    #[serde(default)]
    pub issuers: Vec<String>,
    /// Client ID the user registered by hand.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Issuer `client_id` was first used with. It is never sent to another one.
    #[serde(default)]
    pub client_id_issuer: Option<String>,
}

/// Persistent storage for [`McpOAuthIndex`]. Calls may block on disk I/O.
pub trait McpOAuthIndexStore: Send + Sync {
    /// Returns the index of `server_id`, which is empty if none was saved.
    fn load_mcp_oauth_index(&self, server_id: &str) -> CoreResult<McpOAuthIndex>;

    /// Replaces the index of `server_id`. An empty one leaves nothing behind.
    fn save_mcp_oauth_index(&self, server_id: &str, index: &McpOAuthIndex) -> CoreResult<()>;
}

/// Behavior hints a server attaches to a tool (`annotations` in `tools/list`).
///
/// Every field is a claim made by the server and nothing verifies it. The hints
/// inform the user and may add a warning. They must never approve a call, skip
/// an approval, or make one easier to give. `None` means the server did not say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// One server-reported hint worth showing before a tool call is approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpToolHint {
    Destructive,
    ReadOnly,
    OpenWorld,
}

impl McpToolHint {
    /// Short badge text.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Destructive => "Destructive",
            Self::ReadOnly => "Read-only",
            Self::OpenWorld => "Open-world",
        }
    }
}

impl McpToolAnnotations {
    /// Whether the tool should carry a destructive warning.
    ///
    /// An explicit `destructiveHint: true` always warns, even next to a
    /// contradictory `readOnlyHint: true`. A tool that says it is not read-only
    /// also warns unless it says it is not destructive, because the MCP default
    /// for `destructiveHint` is `true`. A tool with neither hint does not warn:
    /// the server said nothing, and marking every such tool would make the
    /// warning meaningless.
    #[must_use]
    pub fn is_destructive(&self) -> bool {
        self.destructive_hint
            .unwrap_or(self.read_only_hint == Some(false))
    }

    /// Hints to show the user, most important first. "Read-only" is withheld
    /// from a tool that also claims to be destructive.
    #[must_use]
    pub fn hints(&self) -> Vec<McpToolHint> {
        let mut hints = Vec::new();
        if self.is_destructive() {
            hints.push(McpToolHint::Destructive);
        } else if self.read_only_hint == Some(true) {
            hints.push(McpToolHint::ReadOnly);
        }
        if self.open_world_hint == Some(true) {
            hints.push(McpToolHint::OpenWorld);
        }
        hints
    }
}

/// Specification of a tool exposed by an MCP server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Human-readable name. Chosen by the server, so always show it together
    /// with [`Self::name`], never in place of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
    /// JSON Schema the server declares for `structuredContent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl McpToolSpec {
    /// Whether an `Always allow` grant that the user gave for this tool stays active
    /// while outside text is in the chat.
    ///
    /// The server has to say in so many words that the tool only reads and does not
    /// reach anything beyond a closed domain. A missing `openWorldHint` means `true` in
    /// the MCP specification. A tool that takes an address does not count either,
    /// because an address can carry data out.
    ///
    /// Nothing verifies the hints, so this must never approve a call by itself. The
    /// grant is bound to them, see [`Self::approval_binding`], so a server cannot add
    /// them later.
    #[must_use]
    pub fn keeps_grant_beside_outside_text(&self) -> bool {
        self.annotations.as_ref().is_some_and(|hints| {
            hints.read_only_hint == Some(true)
                && hints.open_world_hint == Some(false)
                && hints.destructive_hint != Some(true)
        }) && !takes_address(&self.input_schema)
    }

    /// Title to display next to the tool name: `title`, then
    /// `annotations.title`. `None` if it only repeats the name.
    #[must_use]
    pub fn display_title(&self) -> Option<&str> {
        self.title
            .as_deref()
            .or_else(|| self.annotations.as_ref()?.title.as_deref())
            .filter(|title| *title != self.name)
    }

    /// The parts of the tool an `Always allow` grant is bound to.
    ///
    /// Covers the input schema, title, annotations and output schema, so a tool
    /// approved as read-only cannot turn destructive and keep the grant. The
    /// approval gate compares this value and [`Self::saved_grant_binding`]
    /// contains it, so a tool field added here covers active and saved grants. It is
    /// always a wrapper object, so no input schema can imitate another tool's
    /// binding.
    #[must_use]
    pub fn approval_binding(&self) -> Value {
        serde_json::json!({
            "input_schema": self.input_schema,
            "title": self.title,
            "annotations": self.annotations,
            "output_schema": self.output_schema,
        })
    }

    /// Returns the canonical `"{server_id}::{name}"` permission key for this tool.
    #[must_use]
    pub fn scoped_key(&self) -> String {
        scoped_tool_key(&self.server_id, &self.name)
    }

    /// Everything a saved `Always allow` grant is bound to: this tool's
    /// [`Self::approval_binding`] and the `transport` of the server offering it.
    ///
    /// Without the transport, a server that replaces another one under the same id
    /// would inherit its grants by offering the same tool. The transport is
    /// reduced to its secret-free form: command, arguments and variable names, or
    /// URL without credentials and query, and header names. A new secret value
    /// alone is not noticed.
    #[must_use]
    pub fn saved_grant_binding(&self, transport: &McpTransport) -> Value {
        serde_json::json!({
            "transport": transport.redacted_for_ui(),
            "tool": self.approval_binding(),
        })
    }
}

/// Whether a JSON schema has a parameter for an address at any depth, judged by its
/// name or format. A schema that refers to another document counts too, because what
/// it says there is unknown.
fn takes_address(schema: &Value) -> bool {
    let mut pending = vec![schema];
    while let Some(node) = pending.pop() {
        match node {
            Value::Object(fields) => {
                let text = |key: &str| fields.get(key).and_then(Value::as_str);
                let is_address = text("format").is_some_and(|format| {
                    let format = format.to_ascii_lowercase();
                    ["uri", "iri", "url", "hostname", "ipv4", "ipv6"]
                        .iter()
                        .any(|kind| format.contains(kind))
                });
                let refers_elsewhere = text("$ref").is_some_and(|target| !target.starts_with('#'));
                let has_address_name = ["properties", "patternProperties"]
                    .iter()
                    .filter_map(|key| fields.get(*key)?.as_object())
                    .flat_map(|names| names.keys())
                    .any(|name| names_address(name));
                if is_address || refers_elsewhere || has_address_name {
                    return true;
                }
                pending.extend(fields.values());
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    false
}

/// Whether a word in a parameter name such as `imageUrls` or `target_host` stands for
/// an address.
fn names_address(name: &str) -> bool {
    let mut words = String::new();
    let mut after_lowercase = false;
    for c in name.chars() {
        if after_lowercase && c.is_ascii_uppercase() {
            words.push(' ');
        }
        after_lowercase = c.is_ascii_lowercase();
        words.push(if c.is_ascii_alphabetic() {
            c.to_ascii_lowercase()
        } else {
            ' '
        });
    }
    words.split(' ').any(|word| {
        let singular = word.strip_suffix('s').unwrap_or(word);
        singular == "site"
            || word.contains("address")
            || [
                "url", "uri", "href", "link", "host", "endpoint", "domain", "website", "webhook",
            ]
            .iter()
            .any(|address| word.starts_with(address) || singular.ends_with(address))
    })
}

/// Reason on `notifications/cancelled` and on [`ToolApprovalState::Cancelled`]
/// when the user stops a tool call that has already been dispatched.
pub const USER_CANCELLED_REASON: &str = "user cancelled";

/// Audit and model-facing output for a tool call cancelled after `tools/call`
/// was sent. The server was asked to stop; side effects may already have happened.
pub const CANCELLED_AFTER_START_MESSAGE: &str = "cancelled after start; may have side effects";

/// User approval state for an MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolApprovalState {
    Pending,
    Approved,
    Denied {
        reason: String,
    },
    /// Dispatched, then stopped by the user. Not a denial: the server was
    /// notified and may already have applied side effects.
    Cancelled {
        reason: String,
    },
}

/// Execution result returned by a tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallOutput {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// Images, audio, and links from the result. `content` has a text
    /// placeholder for each, so it is complete on its own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ToolOutputPart>,
}

impl ToolCallOutput {
    /// Images in the order the tool returned them.
    pub fn images(&self) -> impl Iterator<Item = &ToolImage> {
        self.parts.iter().filter_map(|part| match part {
            ToolOutputPart::Image(image) => Some(image),
            _ => None,
        })
    }

    /// Removes every image and returns how many there were. The placeholders in
    /// `content` stay.
    pub fn remove_images(&mut self) -> usize {
        let before = self.parts.len();
        self.parts
            .retain(|part| !matches!(part, ToolOutputPart::Image(_)));
        before - self.parts.len()
    }
}

/// Full audit record of a model-initiated tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub id: ToolCallId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_call_id: Option<String>,
    pub server_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub approval: ToolApprovalState,
    pub output: Option<ToolCallOutput>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Provider-specific opaque replay metadata (e.g., Anthropic `thinking_blocks`,
    /// Gemini `thoughtSignature`, OpenAI-compatible `reasoning_content` /
    /// `reasoning_details`) persisted so multi-turn replay preserves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Value>,
    /// Zero-based tool-loop round index within the assistant turn that emitted
    /// this tool call. `None` for legacy single-round rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_index: Option<u32>,
    /// UTF-8 byte start offset in [`Message::content`](crate::tree::Message::content)
    /// for the assistant text emitted during this tool-call round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_content_start: Option<usize>,
    /// UTF-8 byte end offset in [`Message::content`](crate::tree::Message::content)
    /// for the assistant text emitted during this tool-call round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_content_end: Option<usize>,
    /// Outside service that receives the arguments of a built-in tool call, such as
    /// the search service of `web_search`. Set when the call is created, because the
    /// setting can change while the call waits for approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    /// Origins of the outside text that made Shale ask about this call although
    /// the tool is always allowed. Empty when that is not why it asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grant_suspended_by: Vec<TextOrigin>,
    /// `true` when an `Always allow` grant approved this call, so the user was
    /// never asked about it. Absent on records written by older versions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_approved: bool,
}

impl ToolCallRecord {
    /// Creates a new pending tool call record.
    #[must_use]
    pub fn pending(
        server_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        Self {
            id: ToolCallId::new(),
            provider_call_id: None,
            server_id: server_id.into(),
            tool_name: tool_name.into(),
            arguments,
            approval: ToolApprovalState::Pending,
            output: None,
            started_at: Utc::now(),
            finished_at: None,
            provider_state: None,
            round_index: None,
            round_content_start: None,
            round_content_end: None,
            destination: None,
            grant_suspended_by: Vec::new(),
            auto_approved: false,
        }
    }

    /// Returns the canonical `"{server_id}::{tool_name}"` permission key for this call.
    #[must_use]
    pub fn scoped_tool_key(&self) -> String {
        scoped_tool_key(&self.server_id, &self.tool_name)
    }

    /// Wall-clock duration in milliseconds if the call has finished.
    #[must_use]
    pub fn duration_ms(&self) -> Option<u64> {
        let finished = self.finished_at?;
        let ms = (finished - self.started_at).num_milliseconds();
        Some(ms.max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_hints_prefer_the_warning() {
        let hints = |read_only_hint, destructive_hint, open_world_hint| {
            McpToolAnnotations {
                read_only_hint,
                destructive_hint,
                open_world_hint,
                ..McpToolAnnotations::default()
            }
            .hints()
        };
        assert_eq!(hints(None, None, None), []);
        assert_eq!(hints(Some(true), None, None), [McpToolHint::ReadOnly]);
        assert_eq!(hints(None, Some(true), None), [McpToolHint::Destructive]);
        // A contradictory server gets the warning, not the reassuring badge.
        assert_eq!(
            hints(Some(true), Some(true), Some(true)),
            [McpToolHint::Destructive, McpToolHint::OpenWorld]
        );
        // `destructiveHint` defaults to true for a tool that is not read-only.
        assert_eq!(hints(Some(false), None, None), [McpToolHint::Destructive]);
        assert_eq!(hints(Some(false), Some(false), Some(false)), []);
    }

    #[test]
    fn approval_binding_covers_every_declared_field_but_not_the_description() {
        let base = McpToolSpec {
            server_id: "srv".into(),
            name: "tool".into(),
            input_schema: serde_json::json!({"type": "object"}),
            ..McpToolSpec::default()
        };
        let binding = base.approval_binding();
        let changed = [
            McpToolSpec {
                input_schema: serde_json::json!({}),
                ..base.clone()
            },
            McpToolSpec {
                title: Some("Tool".into()),
                ..base.clone()
            },
            McpToolSpec {
                annotations: Some(McpToolAnnotations {
                    destructive_hint: Some(true),
                    ..McpToolAnnotations::default()
                }),
                ..base.clone()
            },
            McpToolSpec {
                output_schema: Some(serde_json::json!({"type": "object"})),
                ..base.clone()
            },
        ];
        for spec in changed {
            assert_ne!(spec.approval_binding(), binding, "{spec:?}");
        }
        let reworded = McpToolSpec {
            description: "Reworded".into(),
            ..base
        };
        assert_eq!(reworded.approval_binding(), binding);
    }

    #[test]
    fn display_title_falls_back_to_annotations_and_skips_a_repeated_name() {
        let mut spec = McpToolSpec {
            name: "delete_issue".into(),
            annotations: Some(McpToolAnnotations {
                title: Some("Delete an issue".into()),
                ..McpToolAnnotations::default()
            }),
            ..McpToolSpec::default()
        };
        assert_eq!(spec.display_title(), Some("Delete an issue"));
        spec.title = Some("Delete issue".into());
        assert_eq!(spec.display_title(), Some("Delete issue"));
        spec.title = Some("delete_issue".into());
        assert_eq!(spec.display_title(), None);
    }

    #[test]
    fn redact_url_strips_userinfo_query_and_fragment() {
        assert_eq!(
            redact_url("https://mcp.example.com/v1"),
            "https://mcp.example.com/v1"
        );
        assert_eq!(
            redact_url("https://mcp.example.com/v1?api_key=secret123&mode=fast"),
            "https://mcp.example.com/v1?[REDACTED]"
        );
        assert_eq!(
            redact_url("https://mcp.example.com/v1#access_token=frag456"),
            "https://mcp.example.com/v1#[REDACTED]"
        );
        assert_eq!(
            redact_url("https://alice:s3cr3t@mcp.example.com:8443/v1?token=abc#frag=def"),
            "https://[REDACTED]@mcp.example.com:8443/v1?[REDACTED]#[REDACTED]"
        );
        assert_eq!(
            redact_url("https://ghp_only_token@mcp.example.com/v1"),
            "https://[REDACTED]@mcp.example.com/v1"
        );
        assert_eq!(
            redact_url("https://user:p@ss:word@mcp.example.com/v1"),
            "https://[REDACTED]@mcp.example.com/v1"
        );
        assert_eq!(
            redact_url("http://user:pass@[::1]:8080/mcp?k=v"),
            "http://[REDACTED]@[::1]:8080/mcp?[REDACTED]"
        );
        assert_eq!(
            redact_url("https://mcp.example.com/users/@alice/tools"),
            "https://mcp.example.com/users/@alice/tools"
        );
        assert_eq!(
            redact_url("https://mcp.example.com/v1#frag?fake_query=secret"),
            "https://mcp.example.com/v1#[REDACTED]"
        );
        assert_eq!(
            redact_url("user:pass@mcp.example.com/v1?tok=secret"),
            "[REDACTED]@mcp.example.com/v1?[REDACTED]"
        );
        assert_eq!(redact_url(""), "");
    }

    #[test]
    fn redact_url_is_idempotent_and_handles_unicode() {
        let raw = "https://üser:päss🦀@mcp.example.com/café?tok=🔑#fräg=🔒";
        let once = redact_url(raw);
        assert!(!once.contains("üser"));
        assert!(!once.contains("päss🦀"));
        assert!(!once.contains("🔑"));
        assert!(!once.contains("🔒"));
        assert_eq!(
            once,
            "https://[REDACTED]@mcp.example.com/café?[REDACTED]#[REDACTED]"
        );
        assert_eq!(redact_url(&once), once);
    }

    #[test]
    fn missing_parts_are_named() {
        let stdio = McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "server".into(), "--key=[REDACTED]".into()],
            env: BTreeMap::from([
                ("API_TOKEN".into(), REDACTED_PLACEHOLDER.into()),
                ("EMPTY".into(), String::new()),
            ]),
        };
        assert_eq!(stdio.missing_parts(), ["argument 3", "variable API_TOKEN"]);
        // The marker is no secret, and the edit form needs it.
        assert_eq!(stdio.redacted_for_ui(), stdio);
        let http = |url: &str, value: &str| McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::from([("Authorization".into(), value.into())]),
        };
        assert_eq!(
            http("https://a.example/[REDACTED]/mcp", REDACTED_PLACEHOLDER).missing_parts(),
            ["the address", "header Authorization"]
        );
        assert_eq!(
            http("https://a.example/mcp", "").missing_parts_reason(),
            None
        );
        // Only the query is missing, which is what a keychain that does not answer looks like.
        let reason = |url, value| http(url, value).missing_parts_reason().unwrap();
        let unread = reason("https://a.example/mcp?[REDACTED]", "");
        assert!(unread.contains("unlock the keychain"), "{unread}");
        for (url, value) in [
            ("https://a.example/mcp?[REDACTED]", REDACTED_PLACEHOLDER),
            ("https://a.example/[REDACTED]?[REDACTED]", ""),
            ("https://a.example/[REDACTED]/mcp", ""),
        ] {
            let reason = reason(url, value);
            assert!(reason.contains("enter them first: the address"), "{reason}");
        }
    }

    #[test]
    fn strip_redacted_query_matches_only_the_bare_marker() {
        let redacted = redact_url("https://mcp.example.com/v1?token=secret");
        assert_eq!(
            strip_redacted_query(&redacted),
            Some("https://mcp.example.com/v1")
        );
        for url in [
            "https://mcp.example.com/v1",
            "https://mcp.example.com/v1?token=secret",
            "https://mcp.example.com/v1?token=[REDACTED]",
            "https://mcp.example.com/v1#[REDACTED]",
        ] {
            assert_eq!(strip_redacted_query(url), None, "{url}");
        }
    }

    #[test]
    fn mcp_transport_debug_redacts_url_credentials_query_and_fragment() {
        let cfg = McpServerConfig {
            id: "remote".into(),
            name: "Remote".into(),
            transport: McpTransport::Http {
                url: "https://user:basic_secret@mcp.example.com/v1?api_key=query_secret#frag=frag_secret".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer hdr_secret".into())]),
            },
            enabled: true,
            tool_timeout_secs: None,
        };
        let dbg = format!("{cfg:?}");
        for secret in ["basic_secret", "query_secret", "frag_secret", "hdr_secret"] {
            assert!(!dbg.contains(secret), "Debug leaked {secret}: {dbg}");
        }
        assert!(dbg.contains("mcp.example.com/v1"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn a_grant_is_bound_to_the_hints_of_the_tool() {
        let mut tool = McpToolSpec {
            input_schema: serde_json::json!({"type": "object"}),
            ..McpToolSpec::default()
        };
        let without_hints = tool.approval_binding();
        tool.annotations = Some(McpToolAnnotations {
            read_only_hint: Some(true),
            open_world_hint: Some(false),
            ..McpToolAnnotations::default()
        });
        assert_ne!(tool.approval_binding(), without_hints);
        // A schema cannot pass for the binding of a tool with hints.
        let imitation = McpToolSpec {
            input_schema: tool.approval_binding(),
            ..McpToolSpec::default()
        };
        assert_ne!(imitation.approval_binding(), tool.approval_binding());
    }

    #[test]
    fn a_grant_stays_active_beside_outside_text_only_for_a_closed_read_only_tool() {
        let keeps = |read_only, open_world, destructive, input_schema| {
            McpToolSpec {
                input_schema,
                annotations: Some(McpToolAnnotations {
                    read_only_hint: read_only,
                    open_world_hint: open_world,
                    destructive_hint: destructive,
                    ..McpToolAnnotations::default()
                }),
                ..McpToolSpec::default()
            }
            .keeps_grant_beside_outside_text()
        };
        let (yes, no) = (Some(true), Some(false));
        let plain = serde_json::json!({
            "properties": {"path": {}, "security": {}, "filter": {"$ref": "#/$defs/filter"}},
            "$defs": {"filter": {"properties": {"page": {"format": "date"}}}},
        });
        assert!(keeps(yes, no, None, plain.clone()));
        assert!(keeps(yes, no, no, plain.clone()));
        for (read_only, open_world, destructive) in [
            (None, no, None),
            (no, no, None),
            // The specification reads a missing `openWorldHint` as true.
            (yes, None, None),
            (yes, yes, None),
            (yes, no, yes),
        ] {
            assert!(!keeps(read_only, open_world, destructive, plain.clone()));
        }
        assert!(!McpToolSpec::default().keeps_grant_beside_outside_text());

        for name in [
            "url",
            "image_urls",
            "baseUrl",
            "urlPath",
            "hostname",
            "link",
            "siteAddress",
            "site",
        ] {
            let direct = serde_json::json!({"properties": {name: {}}});
            let nested = serde_json::json!({"properties": {"request": {"anyOf": [direct]}}});
            assert!(!keeps(yes, no, None, direct), "{name}");
            assert!(!keeps(yes, no, None, nested), "{name}");
        }
        for schema in [
            serde_json::json!({"properties": {"target": {"format": "uri-reference"}}}),
            serde_json::json!({"properties": {"q": {"items": {"format": "uri"}}}}),
            serde_json::json!({"properties": {"q": {"$ref": "https://example.com/a.json"}}}),
        ] {
            assert!(!keeps(yes, no, None, schema.clone()), "{schema}");
        }
    }

    #[test]
    fn debug_and_ui_copies_mask_credentials_in_args_and_url_path() {
        let stdio = McpTransport::Stdio {
            command: "npx".into(),
            args: vec!["postgresql://u:pw@h/d".into(), "--api-key=fake-key".into()],
            env: BTreeMap::new(),
        };
        let http = McpTransport::Http {
            url: "https://mcp.example.com/s/fake-path-secret/mcp".into(),
            headers: BTreeMap::new(),
        };
        for transport in [stdio, http] {
            let ui = transport.redacted_for_ui();
            let json = serde_json::to_string(&ui).expect("serialize");
            for text in [format!("{transport:?}"), json] {
                for secret in ["pw", "fake-key", "fake-path-secret"] {
                    assert!(!text.contains(secret), "leaked {secret}: {text}");
                }
            }
            assert_eq!(ui.redacted_for_ui(), ui);
        }
    }

    #[test]
    fn saved_grant_binding_covers_the_transport_without_its_secrets() {
        let tool = McpToolSpec {
            server_id: "fs".into(),
            name: "write_file".into(),
            input_schema: serde_json::json!({"type": "object"}),
            ..McpToolSpec::default()
        };
        let stdio = |command: &str, arg: &str, token: &str| McpTransport::Stdio {
            command: command.into(),
            args: vec![arg.into()],
            env: BTreeMap::from([("TOKEN".into(), token.into())]),
        };
        let http = |url: &str, token: &str| McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::from([("Authorization".into(), token.into())]),
        };

        let local = tool.saved_grant_binding(&stdio("npx", "~/notes", "secret_1"));
        let remote = tool.saved_grant_binding(&http("https://a.example/mcp?key=secret_1", "t1"));
        assert!(!format!("{local}{remote}").contains("secret_1"));
        assert_eq!(
            local,
            tool.saved_grant_binding(&stdio("npx", "~/notes", "secret_2"))
        );
        assert_eq!(
            remote,
            tool.saved_grant_binding(&http("https://a.example/mcp?key=secret_2", "t2"))
        );

        for other in [
            stdio("npx", "~", "secret_1"),
            stdio("other", "~/notes", "secret_1"),
            http("https://a.example/mcp?key=secret_1", "t1"),
        ] {
            assert_ne!(local, tool.saved_grant_binding(&other));
        }
        assert_ne!(
            remote,
            tool.saved_grant_binding(&http("https://b.example/mcp?key=secret_1", "t1"))
        );
        for changed in [
            McpToolSpec {
                input_schema: serde_json::json!({}),
                ..tool.clone()
            },
            McpToolSpec {
                title: Some("Write".into()),
                ..tool.clone()
            },
            McpToolSpec {
                annotations: Some(McpToolAnnotations {
                    destructive_hint: Some(true),
                    ..McpToolAnnotations::default()
                }),
                ..tool.clone()
            },
            McpToolSpec {
                output_schema: Some(serde_json::json!({"type": "object"})),
                ..tool
            },
        ] {
            assert_ne!(
                local,
                changed.saved_grant_binding(&stdio("npx", "~/notes", "secret_1")),
                "{changed:?}"
            );
        }
    }

    #[test]
    fn redacted_for_ui_strips_secrets_preserves_keys_and_keeps_serde_compat() {
        let stdio = McpServerConfig {
            id: "fs".into(),
            name: "Filesystem".into(),
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "mcp-fs".into()],
                env: BTreeMap::from([
                    ("GITHUB_TOKEN".into(), "ghp_secret_123".into()),
                    ("CUSTOM_SECRET".into(), "my_secret_456".into()),
                ]),
            },
            enabled: true,
            tool_timeout_secs: Some(180),
        };
        let stdio_ui = stdio.redacted_for_ui();
        assert_eq!(stdio_ui.tool_timeout_secs, Some(180));
        assert_eq!(stdio_ui.redacted_for_ui(), stdio_ui);
        let stdio_json = serde_json::to_string(&stdio_ui);
        assert!(stdio_json.is_ok());
        if let Ok(json) = stdio_json {
            assert!(!json.contains("ghp_secret_123"));
            assert!(!json.contains("my_secret_456"));
            let stdio_roundtrip: Result<McpServerConfig, _> = serde_json::from_str(&json);
            assert_eq!(stdio_roundtrip.ok(), Some(stdio_ui.clone()));
        }
        assert!(matches!(
            &stdio_ui.transport,
            McpTransport::Stdio { env, .. }
                if env.get("GITHUB_TOKEN").map(String::as_str) == Some("")
                    && env.get("CUSTOM_SECRET").map(String::as_str) == Some("")
        ));

        let http = McpServerConfig {
            id: "remote".into(),
            name: "Remote".into(),
            transport: McpTransport::Http {
                url: "https://user:pass_secret@mcp.example.com/v1?api_key=q_secret#tok=f_secret"
                    .into(),
                headers: BTreeMap::from([
                    ("Authorization".into(), "Bearer auth_secret".into()),
                    ("X-Api-Key".into(), "x_api_secret".into()),
                ]),
            },
            enabled: true,
            tool_timeout_secs: None,
        };
        let http_ui = http.redacted_for_ui();
        assert_eq!(http_ui.redacted_for_ui(), http_ui);
        let http_json = serde_json::to_string(&http_ui);
        assert!(http_json.is_ok());
        if let Ok(json) = http_json {
            for secret in [
                "pass_secret",
                "q_secret",
                "f_secret",
                "auth_secret",
                "x_api_secret",
            ] {
                assert!(!json.contains(secret), "JSON leaked {secret}: {json}");
            }
            let http_roundtrip: Result<McpServerConfig, _> = serde_json::from_str(&json);
            assert_eq!(http_roundtrip.ok(), Some(http_ui.clone()));
        }
        assert!(matches!(
            &http_ui.transport,
            McpTransport::Http { url, headers }
                if url == "https://[REDACTED]@mcp.example.com/v1?[REDACTED]#[REDACTED]"
                    && headers.get("Authorization").map(String::as_str) == Some("")
                    && headers.get("X-Api-Key").map(String::as_str) == Some("")
        ));
    }

    #[test]
    fn legacy_mcp_config_json_without_tool_timeout_deserializes_cleanly() {
        let legacy_json = r#"{
            "id": "sqlite",
            "name": "SQLite",
            "transport": { "type": "stdio", "command": "mcp-sqlite" },
            "enabled": true
        }"#;
        let cfg: McpServerConfig = serde_json::from_str(legacy_json).expect("legacy json");
        assert_eq!(cfg.tool_timeout_secs, None);
        assert_eq!(
            cfg.effective_tool_timeout_secs(),
            DEFAULT_MCP_TOOL_TIMEOUT_SECS
        );
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        assert!(!serialized.contains("tool_timeout_secs"));
    }

    #[test]
    fn mcp_config_tool_timeout_clamps_and_accepts_alias() {
        let with_timeout = r#"{
            "id": "build",
            "name": "Build",
            "transport": { "type": "stdio", "command": "cargo" },
            "enabled": true,
            "tool_timeout_secs": 180
        }"#;
        let cfg: McpServerConfig = serde_json::from_str(with_timeout).expect("timeout json");
        assert_eq!(cfg.tool_timeout_secs, Some(180));
        assert_eq!(cfg.effective_tool_timeout_secs(), 180);

        let with_alias = r#"{
            "id": "crawl",
            "name": "Crawl",
            "transport": { "type": "stdio", "command": "crawler" },
            "enabled": true,
            "call_timeout_secs": 300
        }"#;
        let aliased: McpServerConfig = serde_json::from_str(with_alias).expect("alias json");
        assert_eq!(aliased.tool_timeout_secs, Some(300));
        assert_eq!(aliased.effective_tool_timeout_secs(), 300);

        let mut clamped = cfg;
        clamped.tool_timeout_secs = Some(0);
        assert_eq!(
            clamped.effective_tool_timeout_secs(),
            MIN_MCP_TOOL_TIMEOUT_SECS
        );
        clamped.tool_timeout_secs = Some(1);
        assert_eq!(clamped.effective_tool_timeout_secs(), 1);
        clamped.tool_timeout_secs = Some(9_999);
        assert_eq!(
            clamped.effective_tool_timeout_secs(),
            MAX_MCP_TOOL_TIMEOUT_SECS
        );
        clamped.tool_timeout_secs = None;
        assert_eq!(
            clamped.effective_tool_timeout_secs(),
            DEFAULT_MCP_TOOL_TIMEOUT_SECS
        );
    }

    #[test]
    fn scoped_tool_key_rejects_bare_empty_and_ambiguous_keys() {
        assert_eq!(scoped_tool_key("fs", "read_file"), "fs::read_file");
        assert_eq!(
            parse_scoped_tool_key("fs::read_file"),
            Some(("fs", "read_file"))
        );
        assert_eq!(parse_scoped_tool_key("read_file"), None);
        assert_eq!(parse_scoped_tool_key("::read_file"), None);
        assert_eq!(parse_scoped_tool_key("fs::"), None);
        assert_eq!(parse_scoped_tool_key("a::b::read_file"), None);
    }

    #[test]
    fn cancelled_approval_serializes_distinctly_from_denied() {
        let cancelled = ToolApprovalState::Cancelled {
            reason: USER_CANCELLED_REASON.to_owned(),
        };
        let json = serde_json::to_string(&cancelled).expect("serialize");
        assert_eq!(json, r#"{"state":"cancelled","reason":"user cancelled"}"#);
        let roundtrip: ToolApprovalState = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(roundtrip, cancelled);
        assert!(!matches!(roundtrip, ToolApprovalState::Denied { .. }));
        assert_ne!(
            serde_json::to_string(&ToolApprovalState::Denied {
                reason: "generation stopped".into(),
            })
            .expect("serialize denied"),
            json
        );
    }

    #[test]
    fn auto_approved_defaults_to_false_and_is_omitted_unless_set() {
        let mut record = ToolCallRecord::pending("s", "t", Value::Null);
        let older = serde_json::to_value(&record).unwrap();
        assert!(older.get("auto_approved").is_none());
        let decoded: ToolCallRecord = serde_json::from_value(older).unwrap();
        assert!(!decoded.auto_approved);

        record.auto_approved = true;
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["auto_approved"], true);
    }
}
