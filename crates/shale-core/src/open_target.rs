//! Strict, pure parser for `shale://` URLs, `file://` URLs, and opened document paths.
//!
//! No network, filesystem, or UI access happens here. Every action returned by
//! [`parse_open_url`] or [`validate_open_file_path`] is validated syntactically
//! and bounded in size so callers never auto-send prompts, auto-import files, or
//! auto-install MCP servers without explicit user confirmation.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::ids::ConversationId;
use crate::mcp::{McpTransport, REDACTED_PLACEHOLDER};
use crate::mention::decode_base64;
use crate::save::FileIdentity;

/// Registered custom URL scheme.
pub const SHALE_URL_SCHEME: &str = "shale";

/// Maximum raw byte length accepted for any `shale://` or `file://` URL.
pub const MAX_OPEN_URL_BYTES: usize = 8 * 1024;

/// Maximum byte length accepted for a local file path opened into Shale.
pub const MAX_OPEN_FILE_PATH_BYTES: usize = 4 * 1024;

/// Maximum byte length accepted for a prefilled draft prompt in a deep link.
pub const MAX_PREFILL_PROMPT_BYTES: usize = 4 * 1024;

/// Maximum character length accepted for an MCP server name in a deep link.
pub const MAX_MCP_NAME_CHARS: usize = 128;

/// Maximum decoded JSON byte length accepted for an MCP server config in a deep link.
pub const MAX_MCP_CONFIG_JSON_BYTES: usize = 4 * 1024;

/// Maximum number of URL/file arguments accepted in one CLI launch.
pub const MAX_OPEN_TARGETS_PER_LAUNCH: usize = 16;

/// Allowed lowercase file extensions for document "Open With" and `shale://import`.
pub const OPEN_FILE_EXTENSIONS: &[&str] = &["json", "md", "markdown", "jsonl"];

/// Validation error returned when a URL or opened file path is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpenTargetError {
    #[error("open target is empty")]
    Empty,
    #[error("open target exceeds maximum length of {max_bytes} bytes")]
    TooLong { max_bytes: usize },
    #[error("open target contains disallowed control or direction-override characters")]
    ControlCharacter,
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported URL scheme `{0}`")]
    UnsupportedScheme(String),
    #[error("URL must not contain userinfo")]
    UnexpectedUserInfo,
    #[error("URL must not contain a port")]
    UnexpectedPort,
    #[error("URL must not contain a fragment")]
    UnexpectedFragment,
    #[error("unknown or unsupported `shale://` action `{0}`")]
    UnknownAction(String),
    #[error("invalid file path: {0}")]
    InvalidPath(&'static str),
    #[error("unsupported file extension `{0}` (expected .json, .md, .markdown, or .jsonl)")]
    UnsupportedFileExtension(String),
    #[error("duplicate query parameter `{0}`")]
    DuplicateQueryParam(String),
    #[error("unknown query parameter `{0}`")]
    UnknownQueryParam(String),
    #[error("missing required query parameter `{0}`")]
    MissingQueryParam(&'static str),
    #[error("invalid `{param}` query parameter: {reason}")]
    InvalidQueryValue {
        param: &'static str,
        reason: &'static str,
    },
    #[error("invalid percent-encoding or UTF-8: {0}")]
    InvalidEncoding(&'static str),
}

/// Settings page selectable via `shale://settings/<section>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingsSection {
    General,
    Providers,
    Mcp,
    Appearance,
    Presets,
    Prompts,
    Keybindings,
    UsageCost,
    Data,
}

impl SettingsSection {
    fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "general" => Some(Self::General),
            "providers" => Some(Self::Providers),
            "mcp" => Some(Self::Mcp),
            "appearance" => Some(Self::Appearance),
            "presets" => Some(Self::Presets),
            "prompts" => Some(Self::Prompts),
            "keybindings" => Some(Self::Keybindings),
            "usage" | "usage-cost" => Some(Self::UsageCost),
            "data" => Some(Self::Data),
            _ => None,
        }
    }
}

/// Parsed, validated action encoded by a `shale://` URL.
///
/// None of these actions auto-send prompts, auto-import files, or auto-install
/// MCP servers.
#[derive(Clone, PartialEq, Eq)]
pub enum ShaleUrlAction {
    /// Activate or open a workspace window (`shale://open`).
    OpenWindow,
    /// Open Quick Ask with an optional prefilled draft (`shale://quick-ask[?prompt=...]`).
    QuickAsk { prompt: Option<String> },
    /// Open a blank chat with an optional prefilled draft (`shale://new[?prompt=...]`).
    NewChat { prompt: Option<String> },
    /// Open an existing conversation (`shale://chat/<uuid>`).
    OpenConversation { conversation_id: ConversationId },
    /// Open Settings, optionally at a specific section (`shale://settings[/<section>]`).
    OpenSettings { tab: Option<SettingsSection> },
    /// Propose importing a local file after confirmation (`shale://import?path=<abs-path>`).
    ImportFile { path: String },
    /// Propose adding an MCP server (disabled) after confirmation (`shale://mcp/install?...`).
    InstallMcp { name: String, config_json: String },
}

impl fmt::Debug for ShaleUrlAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenWindow => f.write_str("OpenWindow"),
            Self::QuickAsk { prompt } => f
                .debug_struct("QuickAsk")
                .field("prompt_len", &prompt.as_ref().map(String::len))
                .finish(),
            Self::NewChat { prompt } => f
                .debug_struct("NewChat")
                .field("prompt_len", &prompt.as_ref().map(String::len))
                .finish(),
            Self::OpenConversation { conversation_id } => f
                .debug_struct("OpenConversation")
                .field("conversation_id", conversation_id)
                .finish(),
            Self::OpenSettings { tab } => f.debug_struct("OpenSettings").field("tab", tab).finish(),
            Self::ImportFile { path } => f
                .debug_struct("ImportFile")
                .field("path_len", &path.len())
                .finish(),
            Self::InstallMcp { name, .. } => f
                .debug_struct("InstallMcp")
                .field("name", name)
                .field("config_json", &REDACTED_PLACEHOLDER)
                .finish(),
        }
    }
}

/// Validated target produced by parsing a `shale://` or `file://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Url(ShaleUrlAction),
    File(String),
}

/// Safe, non-mutating UI navigation action requested by a validated `shale://` URL.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OpenUiAction {
    OpenWindow,
    QuickAsk { prompt: Option<String> },
    NewChat { prompt: Option<String> },
    OpenConversation { conversation_id: ConversationId },
    OpenSettings { tab: Option<SettingsSection> },
}

impl fmt::Debug for OpenUiAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenWindow => f.write_str("OpenWindow"),
            Self::QuickAsk { prompt } => f
                .debug_struct("QuickAsk")
                .field("prompt_len", &prompt.as_ref().map(String::len))
                .finish(),
            Self::NewChat { prompt } => f
                .debug_struct("NewChat")
                .field("prompt_len", &prompt.as_ref().map(String::len))
                .finish(),
            Self::OpenConversation { conversation_id } => f
                .debug_struct("OpenConversation")
                .field("conversation_id", conversation_id)
                .finish(),
            Self::OpenSettings { tab } => f.debug_struct("OpenSettings").field("tab", tab).finish(),
        }
    }
}

/// Classification hint produced by sniffing a file before the user confirms import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportFileKind {
    ChatArchive,
    ExternalConfig,
    Ambiguous,
}

/// Confirmation prompt payload for an opened file. Nothing has been imported yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportFileProposal {
    pub path: String,
    pub file_name: String,
    pub suggested_kind: ImportFileKind,
    pub summary: String,
    /// Identity of the regular file that was inspected (`(dev, ino)` on Unix,
    /// volume/file index on Windows, plus size and mtime) so confirmation
    /// refuses to import a swapped or modified file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_file: Option<FileIdentity>,
}

/// Redacted confirmation prompt payload for a `shale://mcp/install` request.
///
/// Any secret values extracted from the deep link stay inside the engine until
/// the user confirms or cancels; `transport` is always redacted for UI display.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpInstallProposal {
    pub proposal_id: String,
    pub server_id: String,
    pub name: String,
    pub transport: McpTransport,
    pub secret_names: Vec<String>,
    pub warnings: Vec<String>,
}

impl fmt::Debug for McpInstallProposal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpInstallProposal")
            .field("proposal_id", &self.proposal_id)
            .field("server_id", &self.server_id)
            .field("name", &self.name)
            .field("transport", &self.transport.redacted_for_ui())
            .field("secret_names", &self.secret_names)
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// Returns `true` when `arg` begins with an RFC 3986 URL scheme (`scheme:...`)
/// rather than a Windows drive prefix (`C:\...` or `C:/...`).
#[must_use]
pub fn is_url_like_arg(arg: &str) -> bool {
    let Some((scheme, rest)) = arg.split_once(':') else {
        return false;
    };
    if scheme.is_empty() {
        return false;
    }
    if scheme.len() == 1
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && rest.starts_with(['\\', '/'])
    {
        return false;
    }
    let bytes = scheme.as_bytes();
    bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Parses a `shale://` or `file://` URL into a validated [`OpenTarget`].
pub fn parse_open_url(raw: &str) -> Result<OpenTarget, OpenTargetError> {
    check_raw_url_envelope(raw)?;
    let Some((scheme, _)) = raw.split_once(':') else {
        return Err(OpenTargetError::InvalidUrl("missing scheme".to_owned()));
    };
    if scheme.eq_ignore_ascii_case(SHALE_URL_SCHEME) {
        parse_shale_url(raw).map(OpenTarget::Url)
    } else if scheme.eq_ignore_ascii_case("file") {
        parse_file_url(raw).map(OpenTarget::File)
    } else {
        Err(OpenTargetError::UnsupportedScheme(
            scheme.to_ascii_lowercase(),
        ))
    }
}

/// Parses a `shale://` URL into a validated [`ShaleUrlAction`].
pub fn parse_shale_url(raw: &str) -> Result<ShaleUrlAction, OpenTargetError> {
    check_raw_url_envelope(raw)?;
    let Some((scheme, after_colon)) = raw.split_once(':') else {
        return Err(OpenTargetError::InvalidUrl("missing scheme".to_owned()));
    };
    if !scheme.eq_ignore_ascii_case(SHALE_URL_SCHEME) {
        return Err(OpenTargetError::UnsupportedScheme(
            scheme.to_ascii_lowercase(),
        ));
    }
    let Some(after_slashes) = after_colon.strip_prefix("//") else {
        return Err(OpenTargetError::InvalidUrl(
            "`shale:` URLs must use `shale://` authority form".to_owned(),
        ));
    };

    let authority_end = after_slashes
        .find(['/', '?', '#'])
        .unwrap_or(after_slashes.len());
    let raw_authority = &after_slashes[..authority_end];
    if raw_authority.contains('@') {
        return Err(OpenTargetError::UnexpectedUserInfo);
    }
    if raw_authority.contains(':') {
        return Err(OpenTargetError::UnexpectedPort);
    }
    if raw.contains('#') {
        return Err(OpenTargetError::UnexpectedFragment);
    }
    let raw_path_end = after_slashes[authority_end..]
        .find('?')
        .map_or(after_slashes.len(), |offset| authority_end + offset);
    let raw_path = &after_slashes[authority_end..raw_path_end];
    reject_ambiguous_url_path(raw_path)?;

    let parsed = Url::parse(raw).map_err(|_| OpenTargetError::InvalidUrl("malformed".into()))?;
    if parsed.scheme() != SHALE_URL_SCHEME {
        return Err(OpenTargetError::UnsupportedScheme(
            parsed.scheme().to_owned(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(OpenTargetError::UnexpectedUserInfo);
    }
    if parsed.port().is_some() {
        return Err(OpenTargetError::UnexpectedPort);
    }
    if parsed.fragment().is_some() {
        return Err(OpenTargetError::UnexpectedFragment);
    }

    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err(OpenTargetError::UnknownAction(String::new()));
    };
    let host = host.to_ascii_lowercase();
    let path = parsed.path();
    reject_ambiguous_url_path(path)?;
    let query = parse_query_map(parsed.query())?;

    match (host.as_str(), path) {
        ("open", "" | "/") => {
            reject_extra_params(&query, &[])?;
            Ok(ShaleUrlAction::OpenWindow)
        }
        ("quick-ask", "" | "/") => {
            reject_extra_params(&query, &["prompt"])?;
            let prompt = optional_prompt(&query)?;
            Ok(ShaleUrlAction::QuickAsk { prompt })
        }
        ("new", "" | "/") => {
            reject_extra_params(&query, &["prompt"])?;
            let prompt = optional_prompt(&query)?;
            Ok(ShaleUrlAction::NewChat { prompt })
        }
        ("chat", path) => {
            reject_extra_params(&query, &[])?;
            let Some(segment) = single_path_segment(path) else {
                return Err(OpenTargetError::UnknownAction(format!("{host}{path}")));
            };
            let conversation_id = segment.parse::<ConversationId>().map_err(|_| {
                OpenTargetError::InvalidQueryValue {
                    param: "conversation_id",
                    reason: "expected a UUID",
                }
            })?;
            Ok(ShaleUrlAction::OpenConversation { conversation_id })
        }
        ("settings", "" | "/") => {
            reject_extra_params(&query, &[])?;
            Ok(ShaleUrlAction::OpenSettings { tab: None })
        }
        ("settings", path) => {
            reject_extra_params(&query, &[])?;
            let Some(segment) = single_path_segment(path) else {
                return Err(OpenTargetError::UnknownAction(format!("{host}{path}")));
            };
            let slug = segment.to_ascii_lowercase();
            let Some(tab) = SettingsSection::from_slug(&slug) else {
                return Err(OpenTargetError::UnknownAction(format!("{host}/{slug}")));
            };
            Ok(ShaleUrlAction::OpenSettings { tab: Some(tab) })
        }
        ("import", "" | "/") => {
            reject_extra_params(&query, &["path"])?;
            let raw_path = query
                .get("path")
                .copied()
                .ok_or(OpenTargetError::MissingQueryParam("path"))?;
            let decoded = percent_decode_strict(raw_path, false, false)?;
            let path = validate_open_file_path(&decoded)?;
            Ok(ShaleUrlAction::ImportFile { path })
        }
        ("mcp", "/install" | "/install/") => {
            reject_extra_params(&query, &["name", "config", "url"])?;
            let raw_name = query
                .get("name")
                .copied()
                .ok_or(OpenTargetError::MissingQueryParam("name"))?;
            let name = percent_decode_strict(raw_name, true, false)?
                .trim()
                .to_owned();
            if name.is_empty() || name.chars().count() > MAX_MCP_NAME_CHARS {
                return Err(OpenTargetError::InvalidQueryValue {
                    param: "name",
                    reason: "must be 1..=128 characters",
                });
            }

            let config_json = match (query.get("config").copied(), query.get("url").copied()) {
                (Some(_), Some(_)) => {
                    return Err(OpenTargetError::InvalidQueryValue {
                        param: "config",
                        reason: "cannot specify both `config` and `url`",
                    });
                }
                (None, None) => {
                    return Err(OpenTargetError::MissingQueryParam("config"));
                }
                (Some(raw_cfg), None) => {
                    let b64 = percent_decode_strict(raw_cfg, false, false)?;
                    let bytes = decode_mcp_base64(&b64)?;
                    let json_text = String::from_utf8(bytes)
                        .map_err(|_| OpenTargetError::InvalidEncoding("MCP config is not UTF-8"))?;
                    if json_text.contains('\0') {
                        return Err(OpenTargetError::ControlCharacter);
                    }
                    let value: serde_json::Value =
                        serde_json::from_str(&json_text).map_err(|_| {
                            OpenTargetError::InvalidQueryValue {
                                param: "config",
                                reason: "must be valid JSON",
                            }
                        })?;
                    if json_has_disallowed_control_chars(&value) {
                        return Err(OpenTargetError::ControlCharacter);
                    }
                    if !value.is_object() {
                        return Err(OpenTargetError::InvalidQueryValue {
                            param: "config",
                            reason: "must be a JSON object",
                        });
                    }
                    serde_json::to_string(&value).map_err(|_| {
                        OpenTargetError::InvalidQueryValue {
                            param: "config",
                            reason: "could not normalize JSON",
                        }
                    })?
                }
                (None, Some(raw_url)) => {
                    let url_str = percent_decode_strict(raw_url, false, false)?;
                    let trimmed = url_str.trim();
                    let parsed_endpoint =
                        Url::parse(trimmed).map_err(|_| OpenTargetError::InvalidQueryValue {
                            param: "url",
                            reason: "must be a valid HTTP(S) URL",
                        })?;
                    if !matches!(parsed_endpoint.scheme(), "http" | "https") {
                        return Err(OpenTargetError::InvalidQueryValue {
                            param: "url",
                            reason: "must use http:// or https://",
                        });
                    }
                    serde_json::json!({ "url": trimmed }).to_string()
                }
            };

            Ok(ShaleUrlAction::InstallMcp { name, config_json })
        }
        _ => Err(OpenTargetError::UnknownAction(format!("{host}{path}"))),
    }
}

/// Parses a local `file://` URL into a validated absolute local file path.
pub fn parse_file_url(raw: &str) -> Result<String, OpenTargetError> {
    check_raw_url_envelope(raw)?;
    if raw.contains('#') {
        return Err(OpenTargetError::UnexpectedFragment);
    }
    if raw.contains('?') {
        return Err(OpenTargetError::InvalidUrl(
            "`file://` URLs must not contain a query string".to_owned(),
        ));
    }
    let Some((scheme, after_colon)) = raw.split_once(':') else {
        return Err(OpenTargetError::InvalidUrl("missing scheme".to_owned()));
    };
    if !scheme.eq_ignore_ascii_case("file") {
        return Err(OpenTargetError::UnsupportedScheme(
            scheme.to_ascii_lowercase(),
        ));
    }
    let Some(after_slashes) = after_colon.strip_prefix("//") else {
        return Err(OpenTargetError::InvalidUrl(
            "`file:` URLs must start with `file://`".to_owned(),
        ));
    };
    let authority_end = after_slashes.find('/').unwrap_or(after_slashes.len());
    let raw_authority = &after_slashes[..authority_end];
    if raw_authority.contains('@') {
        return Err(OpenTargetError::UnexpectedUserInfo);
    }
    if raw_authority.contains(':') {
        return Err(OpenTargetError::UnexpectedPort);
    }
    let raw_before_parse = &after_slashes[authority_end..];
    reject_ambiguous_url_path(raw_before_parse)?;

    let parsed = Url::parse(raw).map_err(|_| OpenTargetError::InvalidUrl("malformed".into()))?;
    if parsed.scheme() != "file" {
        return Err(OpenTargetError::UnsupportedScheme(
            parsed.scheme().to_owned(),
        ));
    }
    match parsed.host_str() {
        None | Some("") => {}
        Some(h) if h.eq_ignore_ascii_case("localhost") => {}
        Some(_) => {
            return Err(OpenTargetError::InvalidPath(
                "remote file:// hosts are not allowed",
            ));
        }
    }
    let raw_path = parsed.path();
    let lower_path = raw_path.to_ascii_lowercase();
    if lower_path.contains("%2f") || lower_path.contains("%5c") || lower_path.contains("%00") {
        return Err(OpenTargetError::InvalidPath(
            "encoded path separators or NUL bytes are not allowed",
        ));
    }
    let mut decoded = percent_decode_strict(raw_path, false, false)?;
    // `file:///C:/dir/chat.json` has a leading slash before the Windows drive letter.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && matches!(bytes[3], b'/' | b'\\')
    {
        decoded.remove(0);
    }
    validate_open_file_path(&decoded)
}

/// Validates an absolute local file path intended for document "Open With" or `shale://import`.
///
/// Rejects relative paths, parent directory traversal (`..`), UNC/network paths
/// (`\\server\share` or `//server/share`), NUL/control/bidi characters,
/// directory paths, NTFS alternate data streams, and unsupported extensions.
pub fn validate_open_file_path(raw: &str) -> Result<String, OpenTargetError> {
    if raw.is_empty() {
        return Err(OpenTargetError::Empty);
    }
    if raw.len() > MAX_OPEN_FILE_PATH_BYTES {
        return Err(OpenTargetError::TooLong {
            max_bytes: MAX_OPEN_FILE_PATH_BYTES,
        });
    }
    if raw.trim().is_empty() {
        return Err(OpenTargetError::InvalidPath("path is whitespace-only"));
    }
    if has_disallowed_control_chars(raw, false) {
        return Err(OpenTargetError::ControlCharacter);
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err(OpenTargetError::InvalidPath(
            "UNC and network share paths are not allowed",
        ));
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err(OpenTargetError::InvalidPath(
            "expected a file path, not a directory",
        ));
    }

    let (is_windows_drive, tail) = split_windows_drive(raw);
    if !is_windows_drive && !raw.starts_with('/') {
        return Err(OpenTargetError::InvalidPath("path must be absolute"));
    }
    if is_windows_drive && tail.contains(':') {
        return Err(OpenTargetError::InvalidPath(
            "alternate data streams are not allowed",
        ));
    }

    validate_path_segments(tail)?;
    Ok(raw.to_owned())
}

/// Validates a relative or absolute CLI file path argument before resolving it
/// against the caller's current working directory.
pub fn validate_cli_file_path(raw: &str) -> Result<(), OpenTargetError> {
    if raw.is_empty() {
        return Err(OpenTargetError::Empty);
    }
    if raw.len() > MAX_OPEN_FILE_PATH_BYTES {
        return Err(OpenTargetError::TooLong {
            max_bytes: MAX_OPEN_FILE_PATH_BYTES,
        });
    }
    if raw.trim().is_empty() {
        return Err(OpenTargetError::InvalidPath("path is whitespace-only"));
    }
    if has_disallowed_control_chars(raw, false) {
        return Err(OpenTargetError::ControlCharacter);
    }
    if raw.starts_with(r"\\") || raw.starts_with("//") {
        return Err(OpenTargetError::InvalidPath(
            "UNC and network share paths are not allowed",
        ));
    }
    if raw.ends_with('/') || raw.ends_with('\\') {
        return Err(OpenTargetError::InvalidPath(
            "expected a file path, not a directory",
        ));
    }

    let (is_windows_drive, tail) = split_windows_drive(raw);
    if is_windows_drive && tail.contains(':') {
        return Err(OpenTargetError::InvalidPath(
            "alternate data streams are not allowed",
        ));
    }
    validate_path_segments(tail)
}

/// Strictly percent-decodes a single pass of UTF-8 text, rejecting malformed
/// `%` escapes, invalid UTF-8, NUL bytes, and disallowed control/bidi characters.
pub fn percent_decode_strict(
    raw: &str,
    allow_plus_as_space: bool,
    allow_newlines: bool,
) -> Result<String, OpenTargetError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'%' => {
                if idx + 2 >= bytes.len() {
                    return Err(OpenTargetError::InvalidEncoding("truncated percent escape"));
                }
                let hi = hex_digit(bytes[idx + 1])
                    .ok_or(OpenTargetError::InvalidEncoding("invalid hex digit"))?;
                let lo = hex_digit(bytes[idx + 2])
                    .ok_or(OpenTargetError::InvalidEncoding("invalid hex digit"))?;
                let byte = (hi << 4) | lo;
                if byte == 0 {
                    return Err(OpenTargetError::ControlCharacter);
                }
                out.push(byte);
                idx += 3;
            }
            b'+' if allow_plus_as_space => {
                out.push(b' ');
                idx += 1;
            }
            b => {
                out.push(b);
                idx += 1;
            }
        }
    }
    let decoded = String::from_utf8(out)
        .map_err(|_| OpenTargetError::InvalidEncoding("decoded text is not valid UTF-8"))?;
    if has_disallowed_control_chars(&decoded, allow_newlines) {
        return Err(OpenTargetError::ControlCharacter);
    }
    Ok(decoded)
}

/// Percent-encodes UTF-8 bytes outside RFC 3986 unreserved characters for safe
/// single-line IPC transport.
#[must_use]
pub fn percent_encode_utf8(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn check_raw_url_envelope(raw: &str) -> Result<(), OpenTargetError> {
    if raw.is_empty() {
        return Err(OpenTargetError::Empty);
    }
    if raw.len() > MAX_OPEN_URL_BYTES {
        return Err(OpenTargetError::TooLong {
            max_bytes: MAX_OPEN_URL_BYTES,
        });
    }
    if has_disallowed_control_chars(raw, false) {
        return Err(OpenTargetError::ControlCharacter);
    }
    if raw.trim() != raw {
        return Err(OpenTargetError::InvalidUrl(
            "URL must not have leading or trailing whitespace".to_owned(),
        ));
    }
    if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(OpenTargetError::InvalidUrl(
            "URL must not contain unencoded whitespace".to_owned(),
        ));
    }
    Ok(())
}

fn has_disallowed_control_chars(text: &str, allow_newlines: bool) -> bool {
    text.chars().any(|ch| {
        if ch == '\0' || ch == '\r' {
            return true;
        }
        if allow_newlines && matches!(ch, '\n' | '\t') {
            return false;
        }
        ch.is_control()
            || matches!(
                ch,
                '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
    })
}

fn json_has_disallowed_control_chars(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => has_disallowed_control_chars(s, false),
        serde_json::Value::Array(items) => items.iter().any(json_has_disallowed_control_chars),
        serde_json::Value::Object(map) => map.iter().any(|(key, val)| {
            has_disallowed_control_chars(key, false) || json_has_disallowed_control_chars(val)
        }),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
    }
}

fn reject_ambiguous_url_path(path: &str) -> Result<(), OpenTargetError> {
    let lower = path.to_ascii_lowercase();
    if path.contains("//")
        || path.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
        || path.split('/').any(|seg| seg == "..")
    {
        return Err(OpenTargetError::InvalidPath(
            "URL path must not contain traversal or encoded separators",
        ));
    }
    Ok(())
}

fn single_path_segment(path: &str) -> Option<&str> {
    let trimmed = path.strip_prefix('/')?;
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    (!trimmed.is_empty() && !trimmed.contains('/')).then_some(trimmed)
}

fn parse_query_map(query: Option<&str>) -> Result<BTreeMap<&str, &str>, OpenTargetError> {
    let mut map = BTreeMap::new();
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(map);
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            return Err(OpenTargetError::InvalidUrl("empty query segment".into()));
        }
        let Some((key, value)) = pair.split_once('=') else {
            return Err(OpenTargetError::InvalidUrl(
                "query parameter must use `key=value` form".into(),
            ));
        };
        if key.is_empty() || key.contains('%') {
            return Err(OpenTargetError::InvalidUrl(
                "invalid query parameter name".into(),
            ));
        }
        if map.insert(key, value).is_some() {
            return Err(OpenTargetError::DuplicateQueryParam(key.to_owned()));
        }
    }
    Ok(map)
}

fn reject_extra_params(
    query: &BTreeMap<&str, &str>,
    allowed: &[&str],
) -> Result<(), OpenTargetError> {
    for &key in query.keys() {
        if !allowed.contains(&key) {
            return Err(OpenTargetError::UnknownQueryParam(key.to_owned()));
        }
    }
    Ok(())
}

fn optional_prompt(query: &BTreeMap<&str, &str>) -> Result<Option<String>, OpenTargetError> {
    let Some(raw) = query.get("prompt").copied() else {
        return Ok(None);
    };
    let decoded = percent_decode_strict(raw, true, true)?;
    if decoded.len() > MAX_PREFILL_PROMPT_BYTES {
        return Err(OpenTargetError::TooLong {
            max_bytes: MAX_PREFILL_PROMPT_BYTES,
        });
    }
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(decoded))
    }
}

fn decode_mcp_base64(raw: &str) -> Result<Vec<u8>, OpenTargetError> {
    let max_encoded_len = MAX_MCP_CONFIG_JSON_BYTES.div_ceil(3) * 4;
    if raw.is_empty() || raw.len() > max_encoded_len {
        return Err(OpenTargetError::InvalidQueryValue {
            param: "config",
            reason: "invalid base64 length",
        });
    }
    if !raw.is_ascii() {
        return Err(OpenTargetError::InvalidEncoding("base64 must be ASCII"));
    }
    let has_std = raw.bytes().any(|b| matches!(b, b'+' | b'/'));
    let has_url = raw.bytes().any(|b| matches!(b, b'-' | b'_'));
    if has_std && has_url {
        return Err(OpenTargetError::InvalidEncoding(
            "base64 mixes standard and URL-safe alphabets",
        ));
    }
    let mut normalized = if has_url {
        raw.replace('-', "+").replace('_', "/")
    } else {
        raw.to_owned()
    };
    let rem = normalized.len() % 4;
    if rem == 1 {
        return Err(OpenTargetError::InvalidEncoding("invalid base64 length"));
    }
    if rem > 0 && !normalized.contains('=') {
        for _ in 0..(4 - rem) {
            normalized.push('=');
        }
    }
    let decoded = decode_base64(&normalized)
        .ok_or(OpenTargetError::InvalidEncoding("invalid base64 payload"))?;
    if decoded.is_empty() || decoded.len() > MAX_MCP_CONFIG_JSON_BYTES {
        return Err(OpenTargetError::TooLong {
            max_bytes: MAX_MCP_CONFIG_JSON_BYTES,
        });
    }
    Ok(decoded)
}

fn split_windows_drive(raw: &str) -> (bool, &str) {
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        (true, &raw[3..])
    } else {
        (false, raw)
    }
}

fn validate_path_segments(tail: &str) -> Result<(), OpenTargetError> {
    let mut last_segment = "";
    for segment in tail.split(['/', '\\']) {
        if segment == ".." {
            return Err(OpenTargetError::InvalidPath(
                "parent directory traversal (`..`) is not allowed",
            ));
        }
        if !segment.is_empty() {
            last_segment = segment;
        }
    }
    if last_segment.is_empty() || last_segment == "." || last_segment.ends_with('.') {
        return Err(OpenTargetError::InvalidPath(
            "expected a regular filename with an extension",
        ));
    }
    let Some((_, ext)) = last_segment.rsplit_once('.') else {
        return Err(OpenTargetError::UnsupportedFileExtension(String::new()));
    };
    let ext_lower = ext.to_ascii_lowercase();
    if !OPEN_FILE_EXTENSIONS.contains(&ext_lower.as_str()) {
        return Err(OpenTargetError::UnsupportedFileExtension(ext_lower));
    }
    Ok(())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_shale_urls() {
        assert_eq!(
            parse_shale_url("shale://open"),
            Ok(ShaleUrlAction::OpenWindow)
        );
        assert_eq!(
            parse_shale_url("SHALE://OPEN/"),
            Ok(ShaleUrlAction::OpenWindow)
        );
        assert_eq!(
            parse_shale_url("shale://quick-ask"),
            Ok(ShaleUrlAction::QuickAsk { prompt: None })
        );
        assert_eq!(
            parse_shale_url("shale://quick-ask?prompt=Hello+world%21"),
            Ok(ShaleUrlAction::QuickAsk {
                prompt: Some("Hello world!".to_owned()),
            })
        );
        assert_eq!(
            parse_shale_url("shale://new?prompt=Line%201%0ALine%202"),
            Ok(ShaleUrlAction::NewChat {
                prompt: Some("Line 1\nLine 2".to_owned()),
            })
        );
        let id = ConversationId::new();
        assert_eq!(
            parse_shale_url(&format!("shale://chat/{id}")),
            Ok(ShaleUrlAction::OpenConversation {
                conversation_id: id,
            })
        );
        assert_eq!(
            parse_shale_url("shale://settings"),
            Ok(ShaleUrlAction::OpenSettings { tab: None })
        );
        assert_eq!(
            parse_shale_url("shale://settings/mcp"),
            Ok(ShaleUrlAction::OpenSettings {
                tab: Some(SettingsSection::Mcp),
            })
        );
        assert_eq!(
            parse_shale_url("shale://settings/usage-cost"),
            Ok(ShaleUrlAction::OpenSettings {
                tab: Some(SettingsSection::UsageCost),
            })
        );
        assert_eq!(
            parse_shale_url("shale://import?path=%2Fhome%2Falice%2FMy%20Exports%2Fchat%2B1.json"),
            Ok(ShaleUrlAction::ImportFile {
                path: "/home/alice/My Exports/chat+1.json".to_owned(),
            })
        );
    }

    #[test]
    fn parses_mcp_install_urls_standard_and_urlsafe_base64_and_url() {
        let std_b64 = crate::mention::encode_base64(br#"{"command":"npx","args":["-y","srv"]}"#);
        let parsed = parse_shale_url(&format!(
            "shale://mcp/install?name=My+Server&config={}",
            percent_encode_utf8(&std_b64)
        ))
        .expect("parse std base64 mcp install");
        match &parsed {
            ShaleUrlAction::InstallMcp { name, config_json } => {
                assert_eq!(name, "My Server");
                let actual: serde_json::Value =
                    serde_json::from_str(config_json).expect("normalized JSON must parse");
                assert_eq!(
                    actual,
                    serde_json::json!({"command": "npx", "args": ["-y", "srv"]})
                );
            }
            other => panic!("expected InstallMcp, got {other:?}"),
        }
        // Debug must redact config_json.
        assert!(!format!("{parsed:?}").contains("npx"));

        // URL-safe unpadded base64.
        let urlsafe = std_b64
            .replace('+', "-")
            .replace('/', "_")
            .trim_end_matches('=')
            .to_owned();
        let parsed_urlsafe =
            parse_shale_url(&format!("shale://mcp/install?name=Server&config={urlsafe}"))
                .expect("parse urlsafe base64");
        assert!(matches!(parsed_urlsafe, ShaleUrlAction::InstallMcp { .. }));

        // Direct HTTP(S) url parameter.
        let parsed_url = parse_shale_url(
            "shale://mcp/install?name=Remote&url=https%3A%2F%2Fmcp.example.com%2Fmcp",
        )
        .expect("parse direct url");
        assert_eq!(
            parsed_url,
            ShaleUrlAction::InstallMcp {
                name: "Remote".to_owned(),
                config_json: r#"{"url":"https://mcp.example.com/mcp"}"#.to_owned(),
            }
        );
    }

    #[test]
    fn rejects_bidi_and_c1_controls_in_mcp_install_json_and_params() {
        let payloads: [&[u8]; 9] = [
            "{\"command\":\"npx\",\"args\":[\"safe\\u202Eevil\"]}".as_bytes(),
            "{\"command\":\"npx\",\"args\":[\"safe\u{202E}evil\"]}".as_bytes(),
            "{\"com\\u202Emand\":\"npx\"}".as_bytes(),
            "{\"com\u{202E}mand\":\"npx\"}".as_bytes(),
            "{\"command\":\"npx\",\"env\":{\"KEY\":\"val\\u2066iso\"}}".as_bytes(),
            "{\"command\":\"npx\",\"env\":{\"KEY\":\"val\u{0085}nel\"}}".as_bytes(),
            "{\"command\":\"npx\",\"env\":{\"KEY\":\"val\\u0085nel\"}}".as_bytes(),
            "{\"command\":\"npx\",\"env\":{\"KEY\":\"val\\u200Fmark\"}}".as_bytes(),
            "{\"command\":\"npx\",\"env\":{\"KEY\":\"val\\u061Calm\"}}".as_bytes(),
        ];
        for raw_json in payloads {
            let b64 = crate::mention::encode_base64(raw_json);
            let url = format!(
                "shale://mcp/install?name=Demo&config={}",
                percent_encode_utf8(&b64)
            );
            assert_eq!(
                parse_open_url(&url),
                Err(OpenTargetError::ControlCharacter),
                "must reject JSON payload {}",
                String::from_utf8_lossy(raw_json)
            );
        }
        assert_eq!(
            parse_open_url("shale://new?prompt=hi%E2%80%8Fthere"),
            Err(OpenTargetError::ControlCharacter)
        );
        assert_eq!(
            parse_open_url(
                "shale://mcp/install?name=Demo%E2%80%8E&url=https%3A%2F%2Fmcp.example.com"
            ),
            Err(OpenTargetError::ControlCharacter)
        );
    }

    #[test]
    fn parses_local_file_urls_and_rejects_remote_or_traversal() {
        assert_eq!(
            parse_open_url("file:///home/alice/My%20Chats/conversations.json"),
            Ok(OpenTarget::File(
                "/home/alice/My Chats/conversations.json".to_owned()
            ))
        );
        assert_eq!(
            parse_open_url("file://localhost/tmp/export.md"),
            Ok(OpenTarget::File("/tmp/export.md".to_owned()))
        );
        assert_eq!(
            parse_open_url("file:///C:/Users/alice/chat.json"),
            Ok(OpenTarget::File("C:/Users/alice/chat.json".to_owned()))
        );

        for bad in [
            "file://evil.example/share/chat.json",
            "file:///tmp/../etc/passwd.json",
            "file:///tmp/chat.json?foo=bar",
            "file:///tmp/chat.json#frag",
            "file:///tmp/%2e%2e/chat.json",
            "file:///tmp/a%2fb.json",
            "file:///tmp/a%00b.json",
            "file:///tmp/script.sh",
            "file:////server/share/chat.json",
        ] {
            assert!(parse_open_url(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn rejects_malformed_oversized_unknown_and_injection_urls() {
        let oversized = format!("shale://new?prompt={}", "a".repeat(MAX_OPEN_URL_BYTES));
        let over_prompt = format!(
            "shale://new?prompt={}",
            "a".repeat(MAX_PREFILL_PROMPT_BYTES + 1)
        );
        for bad in [
            "",
            "   ",
            "shale:open",
            "http://example.com",
            "javascript:alert(1)",
            "shale://",
            "shale://unknown",
            "shale://user:pass@open",
            "shale://open:8080",
            "shale://open#frag",
            "shale://open?extra=1",
            "shale://open\n",
            "shale://new?prompt=hi\r\n",
            "shale://new?prompt=a&prompt=b",
            "shale://new?prompt=%ZZ",
            "shale://new?prompt=%00",
            "shale://new?prompt=hi%20\u{202E}evil",
            "shale://chat/not-a-uuid",
            "shale://settings/nonexistent",
            "shale://import?path=relative/chat.json",
            "shale://import?path=/tmp/../secret.json",
            "shale://import?path=%2Ftmp%2F..%2Fsecret.json",
            "shale://import?path=//server/share/chat.json",
            "shale://import?path=\\\\server\\share\\chat.json",
            "shale://import?path=/tmp/notes.exe",
            "shale://import?path=C:/tmp/chat.json:ads",
            "shale://mcp/install?name=OnlyName",
            "shale://mcp/install?name=Both&config=e30&url=https://mcp.example.com",
            "shale://mcp/install?name=Bad&config=not-base64!",
            "shale://mcp/install?name=Array&config=W10",
            "shale://mcp/install?name=BadUrl&url=javascript:alert(1)",
            "shale://mcp/install?name=&config=e30",
            "shale://open/../admin",
            &oversized,
            &over_prompt,
        ] {
            assert!(parse_open_url(bad).is_err(), "must reject {bad:?}");
        }
        // Double-encoding must not turn into traversal.
        assert!(
            parse_open_url("shale://import?path=%2Ftmp%2F%252e%252e%2Fchat.json").is_ok()
                && !matches!(
                    parse_open_url("shale://import?path=%2Ftmp%2F%252e%252e%2Fchat.json"),
                    Ok(OpenTarget::Url(ShaleUrlAction::ImportFile { ref path })) if path.contains("/../")
                )
        );
    }

    #[test]
    fn url_like_arg_distinguishes_schemes_from_windows_drives() {
        assert!(is_url_like_arg("shale://open"));
        assert!(is_url_like_arg("FILE:///tmp/a.json"));
        assert!(is_url_like_arg("https://example.com"));
        assert!(is_url_like_arg("javascript:alert(1)"));
        assert!(!is_url_like_arg(r"C:\Users\alice\chat.json"));
        assert!(!is_url_like_arg("C:/Users/alice/chat.json"));
        assert!(!is_url_like_arg("/home/alice/chat.json"));
        assert!(!is_url_like_arg("./chat.json"));
    }

    #[test]
    fn percent_encode_and_decode_roundtrip_unicode_and_spaces() {
        let path = "/home/alice/My Exports/日本語 + chat #1.json";
        let encoded = percent_encode_utf8(path);
        assert!(!encoded.contains(' ') && !encoded.contains('#'));
        assert_eq!(
            percent_decode_strict(&encoded, false, false).as_deref(),
            Ok(path)
        );
    }
}
