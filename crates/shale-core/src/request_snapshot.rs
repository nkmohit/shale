//! Bounded, secret-redacted snapshots of outgoing provider chat requests for the Inspector.
//!
//! Snapshots are stored separately from `Message` rows so opening large conversation trees
//! never pulls request payloads into memory. Every text and JSON field passes through
//! [`redact_request_text`] / [`redact_request_json`] and strict size caps before storage
//! and again when rendered or copied.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{ModelParams, ProviderKind, SecretKey};
use crate::tree::{AttachmentKind, Role};

/// Hard ceiling on the serialized JSON size (in bytes) of a single message request snapshot.
pub const MAX_REQUEST_SNAPSHOT_BYTES: usize = 128 * 1024;

/// Maximum number of tool-calling rounds retained in one snapshot (round 0 plus newest rounds).
pub const MAX_REQUEST_SNAPSHOT_ROUNDS: usize = 8;

/// Maximum number of messages retained per captured round.
pub const MAX_REQUEST_SNAPSHOT_MESSAGES: usize = 64;

/// Maximum number of tool definitions retained per captured round.
pub const MAX_REQUEST_SNAPSHOT_TOOLS: usize = 64;

/// Default per-field UTF-8 byte cap for system prompts, message content, reasoning, and tool output.
pub const MAX_REQUEST_TEXT_FIELD_BYTES: usize = 16 * 1024;

/// Default UTF-8 byte cap for a tool's description or serialized JSON input schema.
pub const MAX_REQUEST_TOOL_SCHEMA_BYTES: usize = 4 * 1024;

/// Maximum number of message request snapshots retained in SQLite (oldest evicted first).
pub const MAX_STORED_REQUEST_SNAPSHOTS: usize = 200;

/// Maximum combined serialized byte size of all stored request snapshots in SQLite.
pub const MAX_STORED_REQUEST_SNAPSHOT_TOTAL_BYTES: usize = 16 * 1024 * 1024;

const TRUNCATION_MARKER: &str = "\n… [truncated]";
const REDACTED: &str = "[REDACTED]";
const REDACTED_QUOTED_DOUBLE: &str = "\"[REDACTED]\"";
const REDACTED_QUOTED_ESCAPED_DOUBLE: &str = "\\\"[REDACTED]\\\"";
const REDACTED_QUOTED_SINGLE: &str = "'[REDACTED]'";
const REDACTED_SECRET: &str = "[REDACTED_SECRET]";
const REDACTED_TOKEN: &str = "[REDACTED_TOKEN]";
const REDACTED_PRIVATE_KEY: &str = "[REDACTED_PRIVATE_KEY]";

/// Key prefixes redacted to [`REDACTED_SECRET`], paired with the minimum suffix length.
const SECRET_PREFIXES: &[(&str, usize, bool)] = &[
    // (prefix, min_suffix_len, allow_dot)
    ("sk-ant-", 12, false),
    ("sk-proj-", 12, false),
    ("sk_live_", 16, false),
    ("sk_test_", 16, false),
    ("rk_live_", 16, false),
    ("rk_test_", 16, false),
    ("sk-", 16, false),
    ("AIza", 16, false),
    ("github_pat_", 16, false),
    ("ghp_", 16, false),
    ("gho_", 16, false),
    ("ghu_", 16, false),
    ("ghs_", 16, false),
    ("ghr_", 16, false),
    ("xoxb-", 16, false),
    ("xoxp-", 16, false),
    ("xoxa-", 16, false),
    ("xoxr-", 16, false),
    ("xoxs-", 16, false),
    ("xoxe.", 16, true),
    ("xapp-", 16, false),
    ("glpat-", 16, false),
    ("hf_", 20, false),
    ("gsk_", 20, false),
    ("xai-", 20, false),
    ("pplx-", 20, false),
    ("r8_", 20, false),
    ("npm_", 20, false),
    ("pypi-", 20, false),
    ("whsec_", 16, false),
    ("SG.", 20, true),
    ("dop_v1_", 20, false),
    ("ya29.", 20, true),
    ("GOCSPX-", 16, false),
    ("shpat_", 16, false),
    ("tvly-", 16, false),
    ("AGE-SECRET-KEY-", 20, false),
];

/// Case-insensitive HTTP header names whose values are always redacted inside text blobs.
const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "ocp-apim-subscription-key",
    "proxy-authorization",
    "anthropic-api-key",
    "openai-api-key",
    "x-goog-api-key",
    "x-access-token",
    "x-custom-auth",
    "authorization",
    "private-token",
    "x-auth-token",
    "x-csrf-token",
    "x-xsrf-token",
    "x-api-token",
    "xi-api-key",
    "x-api-key",
    "set-cookie",
    "api-key",
    "cookie",
];

/// Case-insensitive suffixes identifying custom/prefixed secret HTTP headers.
const SENSITIVE_HEADER_SUFFIXES: &[&str] = &[
    "-subscription-key",
    "_subscription_key",
    "-authorization",
    "_authorization",
    "-session-token",
    "_session_token",
    "-refresh-token",
    "_refresh_token",
    "-access-token",
    "_access_token",
    "-private-key",
    "_private_key",
    "-auth-token",
    "_auth_token",
    "-csrf-token",
    "_csrf_token",
    "-xsrf-token",
    "_xsrf_token",
    "-secret-key",
    "_secret_key",
    "-api-secret",
    "_api_secret",
    "-api-token",
    "_api_token",
    "-id-token",
    "_id_token",
    "-password",
    "_password",
    "-api-key",
    "_api_key",
    "-apikey",
    "-passwd",
    "_passwd",
    "-secret",
    "_secret",
    "-token",
    "_token",
    "-auth",
    "_auth",
];

/// Lowercased JSON object key names (with `-` and `_` stripped) whose scalar values are redacted.
const SENSITIVE_JSON_KEYS_NORMALIZED: &[&str] = &[
    "ocpapimsubscriptionkey",
    "proxyauthorization",
    "secretaccesskey",
    "anthropicapikey",
    "subscriptionkey",
    "authorization",
    "openaiapikey",
    "xgoogapikey",
    "xaccesstoken",
    "privatetoken",
    "refreshtoken",
    "sessiontoken",
    "clientsecret",
    "accesstoken",
    "bearertoken",
    "xcustomauth",
    "xauthtoken",
    "xcsrftoken",
    "xxsrftoken",
    "xapitoken",
    "apisecret",
    "authtoken",
    "csrftoken",
    "xsrftoken",
    "privatekey",
    "xiapikey",
    "setcookie",
    "xapikey",
    "idtoken",
    "apikey",
    "cookie",
    "secret",
    "password",
    "passwd",
    "token",
];

/// Case-insensitive suffixes identifying standalone `.env` / `KEY=VALUE` credential assignments.
const SENSITIVE_ENV_KEY_SUFFIXES: &[&str] = &[
    "-secret-access-key",
    "_secret_access_key",
    "-subscription-key",
    "_subscription_key",
    "-session-token",
    "_session_token",
    "-refresh-token",
    "_refresh_token",
    "-access-token",
    "_access_token",
    "-bearer-token",
    "_bearer_token",
    "-client-secret",
    "_client_secret",
    "-private-key",
    "_private_key",
    "-secret-key",
    "_secret_key",
    "-access-key",
    "_access_key",
    "-auth-token",
    "_auth_token",
    "-csrf-token",
    "_csrf_token",
    "-xsrf-token",
    "_xsrf_token",
    "-api-secret",
    "_api_secret",
    "-api-token",
    "_api_token",
    "-id-token",
    "_id_token",
    "-credentials",
    "_credentials",
    "-credential",
    "_credential",
    "-password",
    "_password",
    "-api-key",
    "_api_key",
    "-apikey",
    "_apikey",
    "-passwd",
    "_passwd",
    "-secret",
    "_secret",
    "-token",
    "_token",
    "-auth",
    "_auth",
];

/// Shorter exact-match secret values are not scrubbed to avoid corrupting ordinary prose.
const MIN_EXACT_SECRET_LEN: usize = 4;

/// Suffixes on normalized (lowercased, no `-`/`_`) JSON object keys whose scalar values are redacted.
const SENSITIVE_JSON_KEY_SUFFIXES: &[&str] = &[
    "subscriptionkey",
    "authorization",
    "refreshtoken",
    "sessiontoken",
    "clientsecret",
    "privatetoken",
    "accesstoken",
    "bearertoken",
    "privatekey",
    "secretkey",
    "apisecret",
    "authtoken",
    "csrftoken",
    "xsrftoken",
    "apitoken",
    "idtoken",
    "password",
    "apikey",
    "passwd",
    "secret",
];

/// Standard non-secret HTTP headers kept readable when scrubbing `"headers"` JSON maps.
const SAFE_HEADERS_LOWER: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "cache-control",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "date",
    "etag",
    "host",
    "if-modified-since",
    "if-none-match",
    "origin",
    "pragma",
    "range",
    "referer",
    "user-agent",
    "vary",
];

/// JSON Schema metadata keywords kept intact so tool schemas stay readable.
const SCHEMA_KEYWORDS_LOWER: &[&str] = &[
    "$schema",
    "additionalproperties",
    "default",
    "description",
    "enum",
    "items",
    "properties",
    "required",
    "title",
    "type",
];

/// Case-insensitive URL query/fragment parameter names whose values are redacted.
const SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "x-amz-security-token",
    "x-amz-credential",
    "x-goog-credential",
    "x-amz-signature",
    "x-goog-signature",
    "x-goog-api-key",
    "client-secret",
    "client_secret",
    "refresh-token",
    "refresh_token",
    "session-token",
    "session_token",
    "access-token",
    "access_token",
    "bearer-token",
    "x-auth-token",
    "private-key",
    "api-secret",
    "auth-token",
    "auth_token",
    "csrf-token",
    "x-api-key",
    "id-token",
    "id_token",
    "password",
    "api-key",
    "api_key",
    "apikey",
    "secret",
    "signature",
    "passwd",
    "token",
    "auth",
    "key",
    "sig",
];

/// Sanitized, bounded snapshot of the provider request(s) sent for one assistant turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageRequestSnapshot {
    pub provider: ProviderKind,
    pub model: String,
    pub params: ModelParams,
    /// Exact combined system prompt (`params.system_prompt` plus any `Role::System` messages),
    /// matching what providers send on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub native_web_search: bool,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub num_ctx: Option<u32>,
    #[serde(default)]
    pub tools_rejected: bool,
    pub captured_at: DateTime<Utc>,
    #[serde(default)]
    pub rounds: Vec<RequestRoundSnapshot>,
    #[serde(default)]
    pub omitted_rounds: u32,
    #[serde(default)]
    pub truncated: bool,
}

/// One outgoing provider request round within a turn (tool loops produce multiple rounds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestRoundSnapshot {
    pub round_index: u32,
    #[serde(default)]
    pub messages: Vec<RequestMessageSnapshot>,
    #[serde(default)]
    pub omitted_messages: u32,
    #[serde(default)]
    pub tools: Vec<RequestToolSnapshot>,
    #[serde(default)]
    pub omitted_tools: u32,
    /// Number of opaque replay-state entries attached to this round (raw blobs are omitted).
    #[serde(default)]
    pub replay_state_entries: u32,
    #[serde(default)]
    pub truncated: bool,
}

/// One message entry in a captured request round (after RAG and tool-output budgeting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestMessageSnapshot {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<RequestAttachmentSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<RequestToolCallSnapshot>,
    #[serde(default)]
    pub truncated: bool,
}

/// Metadata summary for an attachment in a captured request (binary/base64 payloads are omitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestAttachmentSnapshot {
    pub name: String,
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub size_bytes: u64,
    pub data_included: bool,
}

/// Tool call and optional result inside a captured request message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestToolCallSnapshot {
    pub server_id: String,
    pub tool_name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub image_count: usize,
    #[serde(default)]
    pub truncated: bool,
}

/// Tool schema offered to the model in a captured request round.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestToolSnapshot {
    pub wire_name: String,
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub truncated: bool,
}

/// Progressive size-reduction policy applied while enforcing [`MAX_REQUEST_SNAPSHOT_BYTES`].
#[derive(Clone, Copy)]
struct BoundBudget {
    max_rounds: usize,
    max_messages: usize,
    max_tools: usize,
    max_text_bytes: usize,
    max_schema_bytes: usize,
    drop_schemas: bool,
}

const BOUND_STAGES: &[BoundBudget] = &[
    BoundBudget {
        max_rounds: MAX_REQUEST_SNAPSHOT_ROUNDS,
        max_messages: MAX_REQUEST_SNAPSHOT_MESSAGES,
        max_tools: MAX_REQUEST_SNAPSHOT_TOOLS,
        max_text_bytes: MAX_REQUEST_TEXT_FIELD_BYTES,
        max_schema_bytes: MAX_REQUEST_TOOL_SCHEMA_BYTES,
        drop_schemas: false,
    },
    BoundBudget {
        max_rounds: 6,
        max_messages: 32,
        max_tools: 32,
        max_text_bytes: 4 * 1024,
        max_schema_bytes: 1024,
        drop_schemas: false,
    },
    BoundBudget {
        max_rounds: 4,
        max_messages: 16,
        max_tools: 16,
        max_text_bytes: 1024,
        max_schema_bytes: 512,
        drop_schemas: false,
    },
    BoundBudget {
        max_rounds: 2,
        max_messages: 8,
        max_tools: 8,
        max_text_bytes: 256,
        max_schema_bytes: 0,
        drop_schemas: true,
    },
    BoundBudget {
        max_rounds: 1,
        max_messages: 4,
        max_tools: 4,
        max_text_bytes: 128,
        max_schema_bytes: 0,
        drop_schemas: true,
    },
];

impl MessageRequestSnapshot {
    /// Appends another tool-calling round while keeping storage strictly bounded and sanitized.
    pub fn append_round(&mut self, round: RequestRoundSnapshot) {
        self.rounds.push(round);
        self.sanitize_and_bound();
    }

    /// Redacts secrets across all fields and enforces structural and total byte-size ceilings.
    pub fn sanitize_and_bound(&mut self) {
        self.redact_all();
        self.apply_budget(BOUND_STAGES[0]);

        for budget in &BOUND_STAGES[1..] {
            if self.serialized_byte_len() <= MAX_REQUEST_SNAPSHOT_BYTES {
                return;
            }
            self.truncated = true;
            self.apply_budget(*budget);
        }

        // Last-resort safeguard if extreme metadata still exceeds the byte budget.
        while self.serialized_byte_len() > MAX_REQUEST_SNAPSHOT_BYTES {
            self.truncated = true;
            if let Some(last) = self.rounds.last_mut() {
                if !last.tools.is_empty() {
                    last.tools.pop();
                    last.omitted_tools = last.omitted_tools.saturating_add(1);
                    last.truncated = true;
                    continue;
                }
                if !last.messages.is_empty() {
                    last.messages.remove(0);
                    last.omitted_messages = last.omitted_messages.saturating_add(1);
                    last.truncated = true;
                    continue;
                }
            }
            if !self.rounds.is_empty() {
                self.rounds.remove(0);
                self.omitted_rounds = self.omitted_rounds.saturating_add(1);
                continue;
            }
            if let Some(ref mut sp) = self.system_prompt
                && !sp.is_empty()
            {
                sp.clear();
                continue;
            }
            if let Some(ref mut sp) = self.params.system_prompt
                && !sp.is_empty()
            {
                sp.clear();
                continue;
            }
            truncate_in_place(&mut self.model, 128);
            break;
        }
    }

    /// Returns the serialized JSON length in bytes (0 only if serialization unexpectedly fails).
    #[must_use]
    pub fn serialized_byte_len(&self) -> usize {
        serde_json::to_vec(self).map_or(0, |bytes| bytes.len())
    }

    /// Returns a pretty-printed, freshly redacted JSON representation suitable for viewing or copying.
    #[must_use]
    pub fn to_redacted_pretty_json(&self) -> String {
        let mut sanitized = self.clone();
        sanitized.sanitize_and_bound();
        serde_json::to_string_pretty(&sanitized).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Replaces exact known credential values across all snapshot fields before pattern
    /// redaction or truncation can split them.
    pub fn scrub_known_secrets<I, S>(&mut self, values: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let scrubber = RequestSecretScrubber::new(values);
        if scrubber.is_empty() {
            return;
        }
        self.model = scrubber.scrub_text(&self.model);
        if let Some(ref mut sp) = self.params.system_prompt {
            *sp = scrubber.scrub_text(sp);
        }
        if let Some(ref mut sp) = self.system_prompt {
            *sp = scrubber.scrub_text(sp);
        }
        for round in &mut self.rounds {
            for msg in &mut round.messages {
                msg.content = scrubber.scrub_text(&msg.content);
                if let Some(ref mut r) = msg.reasoning {
                    *r = scrubber.scrub_text(r);
                }
                for att in &mut msg.attachments {
                    att.name = scrubber.scrub_text(&att.name);
                    att.mime_type = scrubber.scrub_text(&att.mime_type);
                }
                for tc in &mut msg.tool_calls {
                    tc.server_id = scrubber.scrub_text(&tc.server_id);
                    tc.tool_name = scrubber.scrub_text(&tc.tool_name);
                    scrubber.scrub_value(&mut tc.arguments);
                    if let Some(ref mut out) = tc.output {
                        *out = scrubber.scrub_text(out);
                    }
                }
            }
            for tool in &mut round.tools {
                tool.wire_name = scrubber.scrub_text(&tool.wire_name);
                tool.server_id = scrubber.scrub_text(&tool.server_id);
                tool.name = scrubber.scrub_text(&tool.name);
                tool.description = scrubber.scrub_text(&tool.description);
                scrubber.scrub_value(&mut tool.input_schema);
            }
        }
    }

    fn redact_all(&mut self) {
        self.model = redact_request_text(&self.model);
        if let Some(ref mut sp) = self.params.system_prompt {
            *sp = redact_request_text(sp);
        }
        if let Some(ref mut sp) = self.system_prompt {
            *sp = redact_request_text(sp);
        }
        for round in &mut self.rounds {
            for msg in &mut round.messages {
                msg.content = redact_request_text(&msg.content);
                if let Some(ref mut r) = msg.reasoning {
                    *r = redact_request_text(r);
                }
                for att in &mut msg.attachments {
                    att.name = redact_request_text(&att.name);
                    att.mime_type = redact_request_text(&att.mime_type);
                }
                for tc in &mut msg.tool_calls {
                    tc.server_id = redact_request_text(&tc.server_id);
                    tc.tool_name = redact_request_text(&tc.tool_name);
                    redact_request_json(&mut tc.arguments);
                    if let Some(ref mut out) = tc.output {
                        *out = redact_request_text(out);
                    }
                }
            }
            for tool in &mut round.tools {
                tool.wire_name = redact_request_text(&tool.wire_name);
                tool.server_id = redact_request_text(&tool.server_id);
                tool.name = redact_request_text(&tool.name);
                tool.description = redact_request_text(&tool.description);
                redact_request_json(&mut tool.input_schema);
            }
        }
    }

    fn apply_budget(&mut self, budget: BoundBudget) {
        if let Some(ref mut sp) = self.params.system_prompt
            && truncate_in_place(sp, budget.max_text_bytes)
        {
            self.truncated = true;
        }
        if let Some(ref mut sp) = self.system_prompt
            && truncate_in_place(sp, budget.max_text_bytes)
        {
            self.truncated = true;
        }
        if truncate_in_place(&mut self.model, 512) {
            self.truncated = true;
        }

        // Retain round 0 (initial prompt + RAG) and the newest remaining rounds.
        if self.rounds.len() > budget.max_rounds {
            let remove_count = self.rounds.len() - budget.max_rounds;
            let start = usize::from(budget.max_rounds >= 2);
            self.rounds.drain(start..start + remove_count);
            self.omitted_rounds = self
                .omitted_rounds
                .saturating_add(u32::try_from(remove_count).unwrap_or(u32::MAX));
            self.truncated = true;
        }

        for round in &mut self.rounds {
            // Retain system messages plus the newest messages so the active user turn
            // and tool outputs remain visible when history is long.
            if round.messages.len() > budget.max_messages {
                let mut system_indices = Vec::new();
                for (ix, m) in round.messages.iter().enumerate() {
                    if m.role == Role::System {
                        system_indices.push(ix);
                    }
                }
                let mut keep = Vec::with_capacity(budget.max_messages);
                let sys_budget = system_indices.len().min(budget.max_messages / 2);
                keep.extend(system_indices.into_iter().take(sys_budget));
                let tail_budget = budget.max_messages.saturating_sub(keep.len());
                let mut tail = Vec::with_capacity(tail_budget);
                for ix in (0..round.messages.len()).rev() {
                    if tail.len() >= tail_budget {
                        break;
                    }
                    if !keep.contains(&ix) {
                        tail.push(ix);
                    }
                }
                tail.reverse();
                keep.extend(tail);
                keep.sort_unstable();

                let removed = round.messages.len().saturating_sub(keep.len());
                let mut next = Vec::with_capacity(keep.len());
                let mut old = std::mem::take(&mut round.messages)
                    .into_iter()
                    .enumerate()
                    .peekable();
                for want in keep {
                    while let Some((ix, _)) = old.peek() {
                        if *ix < want {
                            let _ = old.next();
                        } else {
                            break;
                        }
                    }
                    if let Some((_, msg)) = old.next() {
                        next.push(msg);
                    }
                }
                round.messages = next;
                round.omitted_messages = round
                    .omitted_messages
                    .saturating_add(u32::try_from(removed).unwrap_or(u32::MAX));
                round.truncated = true;
                self.truncated = true;
            }

            if round.tools.len() > budget.max_tools {
                let removed = round.tools.len() - budget.max_tools;
                round.tools.truncate(budget.max_tools);
                round.omitted_tools = round
                    .omitted_tools
                    .saturating_add(u32::try_from(removed).unwrap_or(u32::MAX));
                round.truncated = true;
                self.truncated = true;
            }

            for msg in &mut round.messages {
                let mut msg_truncated = false;
                msg_truncated |= truncate_in_place(&mut msg.content, budget.max_text_bytes);
                if let Some(ref mut r) = msg.reasoning {
                    msg_truncated |= truncate_in_place(r, budget.max_text_bytes);
                }
                for att in &mut msg.attachments {
                    msg_truncated |= truncate_in_place(&mut att.name, 256);
                }
                for tc in &mut msg.tool_calls {
                    let mut tc_truncated = false;
                    tc_truncated |= truncate_in_place(&mut tc.server_id, 128);
                    tc_truncated |= truncate_in_place(&mut tc.tool_name, 128);
                    if budget.drop_schemas {
                        if tc.arguments != Value::Null {
                            tc.arguments = Value::String("[truncated]".to_owned());
                            tc_truncated = true;
                        }
                    } else {
                        tc_truncated |=
                            truncate_json_value(&mut tc.arguments, budget.max_text_bytes);
                    }
                    if let Some(ref mut out) = tc.output {
                        tc_truncated |= truncate_in_place(out, budget.max_text_bytes);
                    }
                    if tc_truncated {
                        tc.truncated = true;
                        msg_truncated = true;
                    }
                }
                if msg_truncated {
                    msg.truncated = true;
                    round.truncated = true;
                    self.truncated = true;
                }
            }

            for tool in &mut round.tools {
                let mut tool_truncated = false;
                tool_truncated |= truncate_in_place(&mut tool.wire_name, 128);
                tool_truncated |= truncate_in_place(&mut tool.server_id, 128);
                tool_truncated |= truncate_in_place(&mut tool.name, 128);
                let desc_cap = if budget.drop_schemas {
                    budget.max_text_bytes.min(160)
                } else {
                    budget.max_schema_bytes
                };
                tool_truncated |= truncate_in_place(&mut tool.description, desc_cap);
                if budget.drop_schemas {
                    if !matches!(tool.input_schema, Value::Null)
                        && tool.input_schema != Value::String("[truncated]".to_owned())
                    {
                        tool.input_schema = Value::String("[truncated]".to_owned());
                        tool_truncated = true;
                    }
                } else {
                    tool_truncated |=
                        truncate_json_value(&mut tool.input_schema, budget.max_schema_bytes);
                }
                if tool_truncated {
                    tool.truncated = true;
                    round.truncated = true;
                    self.truncated = true;
                }
            }
        }
    }
}

/// Truncates `text` to at most `max_bytes` UTF-8 bytes, appending a truncation marker
/// when cut. Returns `true` if `text` was shortened.
fn truncate_in_place(text: &mut String, max_bytes: usize) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    if max_bytes <= TRUNCATION_MARKER.len() {
        let end = floor_char_boundary(text, max_bytes);
        text.truncate(end);
        return true;
    }
    let keep = floor_char_boundary(text, max_bytes - TRUNCATION_MARKER.len());
    text.truncate(keep);
    text.push_str(TRUNCATION_MARKER);
    true
}

fn truncate_json_value(value: &mut Value, max_bytes: usize) -> bool {
    let encoded_len = serde_json::to_vec(value).map_or(0, |b| b.len());
    if encoded_len <= max_bytes {
        return false;
    }
    let mut text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    truncate_in_place(&mut text, max_bytes);
    *value = Value::String(text);
    true
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonMapContext {
    Normal,
    Headers,
    Env,
}

fn is_sensitive_json_key(key: &str) -> bool {
    let normalized: String = key
        .bytes()
        .filter(|b| !matches!(b, b'-' | b'_'))
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    SENSITIVE_JSON_KEYS_NORMALIZED.contains(&normalized.as_str())
        || SENSITIVE_JSON_KEY_SUFFIXES
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

fn is_sensitive_env_key(lower: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "credential",
        "password",
        "bearer",
        "cookie",
        "passwd",
        "secret",
        "token",
        "auth",
        "cert",
        "dsn",
        "key",
        "sig",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Recursively redacts sensitive object-key values and inline secrets inside a JSON value.
///
/// Object values (such as JSON Schema `"properties": { "api_key": { "type": "string" } }`)
/// are traversed rather than replaced wholesale so tool schemas remain readable while
/// literal credential values are scrubbed.
pub fn redact_request_json(value: &mut Value) {
    redact_request_json_inner(value, JsonMapContext::Normal);
}

fn redact_request_json_inner(value: &mut Value, map_ctx: JsonMapContext) {
    match value {
        Value::String(s) => {
            let redacted = redact_request_text(s);
            if redacted != *s {
                *s = redacted;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_request_json_inner(item, JsonMapContext::Normal);
            }
        }
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                let lower = key.to_ascii_lowercase();
                let is_schema_keyword = SCHEMA_KEYWORDS_LOWER.contains(&lower.as_str());
                let is_sensitive_key = is_sensitive_json_key(key)
                    || match map_ctx {
                        JsonMapContext::Normal => false,
                        JsonMapContext::Headers => {
                            !is_schema_keyword && !SAFE_HEADERS_LOWER.contains(&lower.as_str())
                        }
                        JsonMapContext::Env => !is_schema_keyword && is_sensitive_env_key(&lower),
                    };
                if is_sensitive_key && !matches!(val, Value::Object(_) | Value::Null) {
                    *val = Value::String(REDACTED.to_owned());
                } else {
                    let child_ctx = match lower.as_str() {
                        "headers" => JsonMapContext::Headers,
                        "env" => JsonMapContext::Env,
                        _ => JsonMapContext::Normal,
                    };
                    redact_request_json_inner(val, child_ctx);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Redacts PEM private keys, HTTP authorization/API-key/cookie headers, bearer and basic
/// credentials, known API key formats, JWTs, URL userinfo credentials, and sensitive URL
/// query parameters from `input`.
///
/// Ordinary local paths, emails, and non-sensitive query strings are preserved so local
/// request debugging remains useful.
#[must_use]
pub fn redact_request_text(input: &str) -> String {
    let pem_scrubbed = redact_pem_private_keys(input);
    redact_inline_request_secrets(&pem_scrubbed)
}

/// Exact-value credential scrubber zeroized on drop, mirroring `shale-mcp`'s `SecretScrubber`.
struct RequestSecretScrubber {
    /// Longest first so compound values (e.g. `Bearer <tok>`) are replaced before their parts.
    secrets: Vec<SecretKey>,
}

impl RequestSecretScrubber {
    fn new<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut secrets: Vec<SecretKey> = Vec::new();
        for value in values {
            let trimmed = value.as_ref().trim();
            if trimmed.is_empty() || trimmed.starts_with("[REDACTED") {
                continue;
            }
            let token = ["Bearer ", "bearer ", "Basic ", "basic "]
                .iter()
                .find_map(|scheme| trimmed.strip_prefix(scheme))
                .map(str::trim);
            for secret in std::iter::once(trimmed).chain(token) {
                if secret.len() >= MIN_EXACT_SECRET_LEN && !secret.starts_with("[REDACTED") {
                    secrets.push(SecretKey::new(secret));
                    if let Ok(encoded) = serde_json::to_string(secret) {
                        // Wrap immediately so `encoded` is zeroized on drop even when unused.
                        let encoded = SecretKey::new(encoded);
                        if let Some(inner) = encoded
                            .expose()
                            .strip_prefix('"')
                            .and_then(|s| s.strip_suffix('"'))
                            && inner != secret
                            && inner.len() >= MIN_EXACT_SECRET_LEN
                        {
                            secrets.push(SecretKey::new(inner));
                        }
                    }
                }
            }
        }
        secrets.sort_by(|a, b| {
            b.len()
                .cmp(&a.len())
                .then_with(|| a.expose().cmp(b.expose()))
        });
        secrets.dedup();
        Self { secrets }
    }

    fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    fn scrub_text(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.secrets {
            let needle = secret.expose();
            if out.contains(needle) {
                out = out.replace(needle, REDACTED);
            }
        }
        out
    }

    fn scrub_value(&self, value: &mut Value) {
        match value {
            Value::String(s) => {
                let scrubbed = self.scrub_text(s);
                if scrubbed != *s {
                    *s = scrubbed;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.scrub_value(item);
                }
            }
            Value::Object(map) => {
                let entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
                for (key, mut val) in entries {
                    let scrubbed_key = self.scrub_text(&key);
                    self.scrub_value(&mut val);
                    map.insert(scrubbed_key, val);
                }
            }
            Value::Number(num) => {
                let text = num.to_string();
                let scrubbed = self.scrub_text(&text);
                if scrubbed != text {
                    *value = Value::String(scrubbed);
                }
            }
            Value::Null | Value::Bool(_) => {}
        }
    }
}

fn is_redacted_placeholder(bytes: &[u8]) -> bool {
    bytes == REDACTED.as_bytes()
        || bytes == REDACTED_SECRET.as_bytes()
        || bytes == REDACTED_TOKEN.as_bytes()
        || bytes == REDACTED_PRIVATE_KEY.as_bytes()
}

/// Monotonically tracks enclosing double / JSON-escaped double quotes on the current line
/// so PEM and inline header scanning detect quoted JSON strings in strictly linear O(N) time.
struct LineQuoteTracker {
    pos: usize,
    in_double: bool,
    in_escaped_double: bool,
    in_json_double: bool,
    after_json_opener: bool,
    in_json_escaped_double: bool,
    after_escaped_json_opener: bool,
}

impl Default for LineQuoteTracker {
    fn default() -> Self {
        Self {
            pos: 0,
            in_double: false,
            in_escaped_double: false,
            in_json_double: false,
            after_json_opener: true,
            in_json_escaped_double: false,
            after_escaped_json_opener: true,
        }
    }
}

impl LineQuoteTracker {
    fn advance_to(&mut self, bytes: &[u8], target: usize) {
        let limit = target.min(bytes.len());
        while self.pos < limit {
            let c = bytes[self.pos];
            if c == b'\n' {
                self.in_double = false;
                self.in_escaped_double = false;
                self.in_json_double = false;
                self.after_json_opener = true;
                self.in_json_escaped_double = false;
                self.after_escaped_json_opener = true;
                self.pos += 1;
                continue;
            }
            if c == b'\\' {
                let bs = count_backslashes(bytes, self.pos);
                let after = self.pos + bs;
                if after < limit && bytes[after] == b'"' {
                    if bs.is_multiple_of(2) {
                        self.in_double = !self.in_double;
                        self.in_escaped_double = false;
                        if self.in_json_double {
                            self.in_json_double = false;
                            self.after_json_opener = false;
                            self.in_json_escaped_double = false;
                            self.after_escaped_json_opener = false;
                        } else if self.after_json_opener {
                            self.in_json_double = true;
                            self.after_json_opener = false;
                            self.in_json_escaped_double = false;
                            self.after_escaped_json_opener = true;
                        } else {
                            self.in_json_escaped_double = false;
                            self.after_escaped_json_opener = false;
                        }
                    } else if bs % 4 == 1 {
                        if !self.in_double {
                            self.in_escaped_double = !self.in_escaped_double;
                        }
                        if !self.in_json_double {
                            self.after_json_opener = false;
                        }
                        if self.in_json_escaped_double {
                            self.in_json_escaped_double = false;
                            self.after_escaped_json_opener = false;
                        } else if self.after_escaped_json_opener {
                            self.in_json_escaped_double = true;
                            self.after_escaped_json_opener = false;
                        }
                    } else {
                        if !self.in_json_double {
                            self.after_json_opener = false;
                        }
                        if !self.in_json_escaped_double {
                            self.after_escaped_json_opener = false;
                        }
                    }
                    self.pos = after + 1;
                    continue;
                }
                if !self.in_json_double {
                    self.after_json_opener = false;
                }
                if !self.in_json_escaped_double {
                    if bs == 1 && after < limit {
                        match bytes[after] {
                            b'n' | b'r' => {
                                self.after_escaped_json_opener = true;
                                self.pos = after + 1;
                                continue;
                            }
                            b't' => {
                                self.pos = after + 1;
                                continue;
                            }
                            _ => {
                                self.after_escaped_json_opener = false;
                            }
                        }
                    } else {
                        self.after_escaped_json_opener = false;
                    }
                }
                self.pos = after.min(limit);
                continue;
            }
            if c == b'"' {
                self.in_double = !self.in_double;
                self.in_escaped_double = false;
                if self.in_json_double {
                    self.in_json_double = false;
                    self.after_json_opener = false;
                    self.in_json_escaped_double = false;
                    self.after_escaped_json_opener = false;
                } else if self.after_json_opener {
                    self.in_json_double = true;
                    self.after_json_opener = false;
                    self.in_json_escaped_double = false;
                    self.after_escaped_json_opener = true;
                } else {
                    self.in_json_escaped_double = false;
                    self.after_escaped_json_opener = false;
                }
                self.pos += 1;
                continue;
            }
            if !self.in_json_double {
                match c {
                    b'{' | b'[' | b',' | b':' => self.after_json_opener = true,
                    b' ' | b'\t' | b'\r' => {}
                    _ => self.after_json_opener = false,
                }
            }
            if !self.in_json_escaped_double {
                match c {
                    b'{' | b'[' | b',' | b':' => self.after_escaped_json_opener = true,
                    b' ' | b'\t' | b'\r' => {}
                    _ => self.after_escaped_json_opener = false,
                }
            }
            self.pos += 1;
        }
    }

    fn current_quote(&self) -> Option<HeaderQuote> {
        if self.in_double {
            Some(HeaderQuote::Double)
        } else if self.in_escaped_double {
            Some(HeaderQuote::EscapedDouble)
        } else {
            None
        }
    }
}

fn is_json_escaped_quote_delimiter_after(
    bytes: &[u8],
    mut pos: usize,
    allow_outer_quote: bool,
) -> bool {
    while pos < bytes.len() {
        let c = bytes[pos];
        if matches!(c, b' ' | b'\t' | b'\r') {
            pos += 1;
            continue;
        }
        if allow_outer_quote && c == b'\\' {
            let bs = count_backslashes(bytes, pos);
            if bs % 2 == 1 && matches!(bytes.get(pos + bs), Some(b'n' | b'r' | b't')) {
                pos += bs + 1;
                continue;
            }
        }
        if allow_outer_quote && c == b'"' {
            return is_json_escaped_quote_delimiter_after(bytes, pos + 1, false);
        }
        return matches!(c, b'}' | b']' | b',');
    }
    true
}

fn quote_closing_len(bytes: &[u8], quote_rel: usize, quote: HeaderQuote) -> usize {
    match quote {
        HeaderQuote::Double | HeaderQuote::Single => 1,
        HeaderQuote::EscapedDouble => {
            if bytes.get(quote_rel) == Some(&b'\\') && bytes.get(quote_rel + 1) == Some(&b'"') {
                2
            } else {
                1
            }
        }
    }
}

fn is_json_structural_delimiter_after(bytes: &[u8], mut pos: usize) -> bool {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r') {
        pos += 1;
    }
    matches!(bytes.get(pos), Some(b'}' | b']' | b','))
}

fn find_closing_pem_quote(line_rest: &str, quote: HeaderQuote) -> Option<usize> {
    let bytes = line_rest.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let c = bytes[idx];
        match quote {
            HeaderQuote::Double => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bs % 2 == 1 && idx + bs < bytes.len() {
                        idx += bs + 1;
                    } else {
                        idx += bs;
                    }
                    continue;
                }
                if c == b'"' {
                    return Some(idx);
                }
                idx += 1;
            }
            HeaderQuote::Single => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bs % 2 == 1 && idx + bs < bytes.len() {
                        idx += bs + 1;
                    } else {
                        idx += bs;
                    }
                    continue;
                }
                if c == b'\'' {
                    return Some(idx);
                }
                idx += 1;
            }
            HeaderQuote::EscapedDouble => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bytes.get(idx + bs) == Some(&b'"') {
                        if bs % 4 == 3 {
                            // Escaped quote inside a JSON-escaped string (`\\\"`).
                            idx += bs + 1;
                            continue;
                        }
                        if bs % 4 == 1 {
                            // Inside a genuine JSON-escaped string, every inner quote is `\\\"`
                            // (`bs % 4 == 3`), so the first `bs % 4 == 1` `\"` must close the
                            // string. If it is not followed by a JSON delimiter, outer quote, or
                            // end of line, this line is not a valid JSON-escaped string — fail
                            // closed immediately rather than matching a later `\"` before `,`/`}`/`]`.
                            return is_json_escaped_quote_delimiter_after(
                                bytes,
                                idx + bs + 1,
                                true,
                            )
                            .then_some(idx + bs - 1);
                        }
                        // Even backslashes before an unescaped `"`: only close if followed by
                        // a JSON structural delimiter or end of line; otherwise fail closed.
                        return is_json_escaped_quote_delimiter_after(bytes, idx + bs + 1, false)
                            .then_some(idx + bs);
                    }
                    idx += bs;
                    continue;
                }
                if c == b'"' {
                    return is_json_escaped_quote_delimiter_after(bytes, idx + 1, false)
                        .then_some(idx);
                }
                idx += 1;
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
struct PemNextLineInfo {
    nl_pos: usize,
    next_line_is_eof: bool,
    next_line_cont_non_last: bool,
    next_line_cont_last: bool,
}

#[derive(Default)]
struct PemNextLineCache {
    /// Cached next `'\n'` at or after the previous monotonic `scan` offset:
    /// `None` = not yet searched, `Some(None)` = no `'\n'` remains to EOF,
    /// `Some(Some(info))` = cached next newline and continuation classification of the line after it.
    cached: Option<Option<PemNextLineInfo>>,
}

impl PemNextLineCache {
    fn line_after(&mut self, input: &str, scan: usize) -> Option<PemNextLineInfo> {
        match self.cached {
            Some(None) => return None,
            Some(Some(info)) if info.nl_pos >= scan => return Some(info),
            _ => {}
        }
        let Some(nl_rel) = input[scan..].find('\n') else {
            self.cached = Some(None);
            return None;
        };
        let nl_pos = scan + nl_rel;
        let next_line_start = nl_pos + 1;
        let next_nl = input[next_line_start..].find('\n');
        let next_line_end = next_nl.map_or(input.len(), |rel| next_line_start + rel);
        let next_line = input[next_line_start..next_line_end].trim();
        let info = PemNextLineInfo {
            nl_pos,
            next_line_is_eof: next_nl.is_none(),
            next_line_cont_non_last: is_pem_continuation_line(next_line, false),
            next_line_cont_last: is_pem_continuation_line(next_line, true),
        };
        self.cached = Some(Some(info));
        Some(info)
    }
}

fn redact_pem_private_keys(input: &str) -> String {
    const BEGIN_MARKER: &str = "-----BEGIN ";
    const END_MARKER: &str = "-----END ";
    const DASHES: &str = "-----";

    if !input.contains(BEGIN_MARKER) {
        return input.to_owned();
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut quote_tracker = LineQuoteTracker::default();
    let mut no_more_private_key_ends = false;
    let mut next_line_cache = PemNextLineCache::default();

    while let Some(rel_begin) = input[cursor..].find(BEGIN_MARKER) {
        let begin_pos = cursor + rel_begin;
        let label_start = begin_pos + BEGIN_MARKER.len();
        let search_limit = floor_char_boundary(input, label_start.saturating_add(512));
        let header_slice = &input[label_start..search_limit];
        let header_line = header_slice.split('\n').next().unwrap_or("");
        let Some(rel_dash) = header_line.find(DASHES) else {
            out.push_str(&input[cursor..label_start]);
            cursor = label_start;
            continue;
        };
        let label = &header_line[..rel_dash];
        let header_end = label_start + rel_dash + DASHES.len();
        if !label.to_ascii_uppercase().contains("PRIVATE KEY") {
            out.push_str(&input[cursor..header_end]);
            cursor = header_end;
            continue;
        }

        quote_tracker.advance_to(bytes, begin_pos);
        // Inside an enclosing double-quoted JSON string (`"..."`), always scan to the
        // enclosing unescaped `"` rather than letting an inner `\"` or `'` close early.
        let pem_quote = if quote_tracker.in_double {
            Some(HeaderQuote::Double)
        } else {
            opening_quote_before(bytes, begin_pos).or_else(|| quote_tracker.current_quote())
        };

        out.push_str(&input[cursor..begin_pos]);
        out.push_str(REDACTED_PRIVATE_KEY);

        let mut matched_end = None;
        if !no_more_private_key_ends {
            let mut end_search = header_end;
            while let Some(rel_end) = input[end_search..].find(END_MARKER) {
                let end_pos = end_search + rel_end;
                let end_label_start = end_pos + END_MARKER.len();
                let end_limit = floor_char_boundary(input, end_label_start.saturating_add(512));
                let end_line = input[end_label_start..end_limit]
                    .split('\n')
                    .next()
                    .unwrap_or("");
                if let Some(end_dash) = end_line.find(DASHES)
                    && end_line[..end_dash]
                        .to_ascii_uppercase()
                        .contains("PRIVATE KEY")
                {
                    matched_end = Some(end_label_start + end_dash + DASHES.len());
                    break;
                }
                end_search = end_label_start;
            }
            if matched_end.is_none() {
                no_more_private_key_ends = true;
            }
        }

        if let Some(block_end) = matched_end {
            cursor = block_end;
            continue;
        }

        // Unclosed PEM block: consume remaining base64/header lines or JSON-escaped tail.
        let mut scan = header_end;
        if let Some(nl_info) = next_line_cache.line_after(input, scan) {
            let line_rest = &input[scan..nl_info.nl_pos];
            // Only treat an unescaped closing quote as ending a JSON string when the PEM
            // started inside quotes and no PEM continuation line follows `\n`.
            if let Some(quote) = pem_quote
                && let Some(quote_rel) = find_closing_pem_quote(line_rest, quote)
            {
                let after_quote =
                    quote_rel + quote_closing_len(line_rest.as_bytes(), quote_rel, quote);
                let json_delimited =
                    is_json_structural_delimiter_after(line_rest.as_bytes(), after_quote);
                let is_last_line = !json_delimited && nl_info.next_line_is_eof;
                let next_is_continuation = if is_last_line {
                    nl_info.next_line_cont_last
                } else {
                    nl_info.next_line_cont_non_last
                };
                if !next_is_continuation {
                    cursor = scan + quote_rel;
                    continue;
                }
            }
            out.push('\n');
            scan = nl_info.nl_pos + 1;
        } else {
            let line_rest = &input[scan..];
            if let Some(quote) = pem_quote
                && let Some(quote_rel) = find_closing_pem_quote(line_rest, quote)
            {
                cursor = scan + quote_rel;
                continue;
            }
            cursor = input.len();
            break;
        }

        while scan < input.len() {
            let next_nl = input[scan..].find('\n');
            let line_end = next_nl.map_or(input.len(), |rel| scan + rel);
            let line = input[scan..line_end].trim();
            if is_pem_continuation_line(line, next_nl.is_none()) {
                if next_nl.is_some() {
                    out.push('\n');
                    scan = line_end + 1;
                } else {
                    scan = input.len();
                }
            } else {
                break;
            }
        }
        cursor = scan;
    }

    out.push_str(&input[cursor..]);
    out
}

fn starts_with_ignore_ascii_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_pem_continuation_line(trimmed: &str, is_last_line: bool) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if starts_with_ignore_ascii_case(bytes, b"PROC-TYPE:")
        || starts_with_ignore_ascii_case(bytes, b"DEK-INFO:")
        || starts_with_ignore_ascii_case(bytes, b"VERSION:")
        || starts_with_ignore_ascii_case(bytes, b"COMMENT:")
    {
        return true;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return false;
    }
    trimmed.len() >= 16 || is_last_line || has_mixed_token_chars(bytes)
}

fn redact_inline_request_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut emitted = 0usize;
    let mut i = 0usize;
    let mut quote_tracker = LineQuoteTracker::default();
    let mut json_tail_cache = JsonTailCache::default();

    while i < len {
        let b = bytes[i];
        if !b.is_ascii() {
            i += 1;
            continue;
        }

        let matched = match_sensitive_header(bytes, i, &mut quote_tracker, &mut json_tail_cache)
            .or_else(|| match_sensitive_json_kv(bytes, i, &mut json_tail_cache))
            .or_else(|| match_sensitive_query_param(bytes, i))
            .or_else(|| match_sensitive_env_assignment(bytes, i))
            .or_else(|| match_url_credentials(bytes, i))
            .or_else(|| match_bearer_or_basic(bytes, i))
            .or_else(|| match_secret_prefix_or_jwt(bytes, i));

        if let Some((start, end, replacement)) = matched {
            out.push_str(&input[emitted..start]);
            out.push_str(replacement);
            emitted = end;
            i = end;
        } else {
            i += 1;
        }
    }

    if emitted == 0 {
        return input.to_owned();
    }
    out.push_str(&input[emitted..]);
    out
}

fn count_backslashes_before(bytes: &[u8], pos: usize) -> usize {
    let mut count = 0usize;
    while count < pos && bytes[pos - 1 - count] == b'\\' {
        count += 1;
    }
    count
}

fn is_header_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'-'))
        || (matches!(prev, b'n' | b'r' | b't') && count_backslashes_before(bytes, idx - 1) % 2 == 1)
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
        || (matches!(prev, b'n' | b'r' | b't') && count_backslashes_before(bytes, idx - 1) % 2 == 1)
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_bearer_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn is_sensitive_header_name(header: &[u8]) -> bool {
    if SENSITIVE_HEADER_NAMES
        .iter()
        .any(|name| header.eq_ignore_ascii_case(name.as_bytes()))
    {
        return true;
    }
    SENSITIVE_HEADER_SUFFIXES.iter().any(|suffix| {
        let s = suffix.as_bytes();
        header.len() > s.len() && header[header.len() - s.len()..].eq_ignore_ascii_case(s)
    })
}

fn is_sensitive_env_assignment_name(key: &[u8]) -> bool {
    let normalized: String = key
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'-' | b'_'))
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    if SENSITIVE_JSON_KEYS_NORMALIZED.contains(&normalized.as_str()) {
        return true;
    }
    SENSITIVE_ENV_KEY_SUFFIXES.iter().any(|suffix| {
        let s = suffix.as_bytes();
        key.len() > s.len() && key[key.len() - s.len()..].eq_ignore_ascii_case(s)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderQuote {
    Double,
    Single,
    EscapedDouble,
}

fn opening_quote_before(bytes: &[u8], i: usize) -> Option<HeaderQuote> {
    if i >= 1 && bytes[i - 1] == b'"' {
        let bs = count_backslashes_before(bytes, i - 1);
        if bs % 2 == 1 {
            Some(HeaderQuote::EscapedDouble)
        } else {
            Some(HeaderQuote::Double)
        }
    } else if i >= 1 && bytes[i - 1] == b'\'' {
        let bs = count_backslashes_before(bytes, i - 1);
        bs.is_multiple_of(2).then_some(HeaderQuote::Single)
    } else {
        None
    }
}

fn consume_opening_quote(bytes: &[u8], mut pos: usize) -> (usize, Option<HeaderQuote>) {
    if pos + 1 < bytes.len() && bytes[pos] == b'\\' && bytes[pos + 1] == b'"' {
        pos += 2;
        (pos, Some(HeaderQuote::EscapedDouble))
    } else if pos < bytes.len() && bytes[pos] == b'"' {
        pos += 1;
        (pos, Some(HeaderQuote::Double))
    } else if pos < bytes.len() && bytes[pos] == b'\'' {
        pos += 1;
        (pos, Some(HeaderQuote::Single))
    } else {
        (pos, None)
    }
}

fn count_backslashes(bytes: &[u8], pos: usize) -> usize {
    let mut count = 0usize;
    while pos + count < bytes.len() && bytes[pos + count] == b'\\' {
        count += 1;
    }
    count
}

enum BackslashScan {
    Advance(usize),
    StopAt(usize),
}

/// Evaluates a backslash run starting at `bytes[idx] == b'\\'` inside an unquoted value
/// in strictly linear O(N) time while respecting backslash parity before `n`/`r`/`t` and `"`.
fn scan_unquoted_backslash_run(
    bytes: &[u8],
    idx: usize,
    stop_on_escaped_tab: bool,
) -> BackslashScan {
    let bs = count_backslashes(bytes, idx);
    match bytes.get(idx + bs) {
        Some(&b'n' | &b'r') => {
            if bs % 2 == 1 {
                BackslashScan::StopAt(idx + bs - 1)
            } else {
                BackslashScan::Advance(idx + bs)
            }
        }
        Some(&b't') if stop_on_escaped_tab => {
            if bs % 2 == 1 {
                BackslashScan::StopAt(idx + bs - 1)
            } else {
                BackslashScan::Advance(idx + bs)
            }
        }
        Some(&b'"') => {
            if bs % 4 == 3 {
                BackslashScan::Advance(idx + bs + 1)
            } else if bs % 4 == 1 {
                BackslashScan::StopAt(idx + bs - 1)
            } else {
                BackslashScan::StopAt(idx + bs)
            }
        }
        _ => BackslashScan::Advance(idx + bs),
    }
}

fn redacted_replacement_for_array(key_quote: Option<HeaderQuote>) -> &'static str {
    match key_quote {
        Some(HeaderQuote::Double) => REDACTED_QUOTED_DOUBLE,
        Some(HeaderQuote::EscapedDouble) => REDACTED_QUOTED_ESCAPED_DOUBLE,
        Some(HeaderQuote::Single) => REDACTED_QUOTED_SINGLE,
        None => REDACTED,
    }
}

struct JsonArrayScan {
    end: usize,
    has_content: bool,
    closed: bool,
    /// True when the array contains JSON string quotes, commas, or nested brackets/braces
    /// (distinguishing JSON arrays like `["key"]` from bare bracket prefixes like `[tag] secret`).
    structured: bool,
}

fn skip_horizontal_ws(bytes: &[u8], mut p: usize) -> usize {
    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t' | b'\r') {
        p += 1;
    }
    p
}

fn skip_json_ws(bytes: &[u8], mut p: usize) -> usize {
    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t' | b'\r' | b'\n') {
        p += 1;
    }
    p
}

fn is_escaped_json_ws_at(bytes: &[u8], pos: usize) -> Option<usize> {
    match bytes.get(pos) {
        Some(b' ' | b'\t' | b'\r' | b'\n') => Some(pos + 1),
        Some(b'\\') if matches!(bytes.get(pos + 1), Some(b'n' | b'r' | b't')) => Some(pos + 2),
        _ => None,
    }
}

fn skip_escaped_json_ws(bytes: &[u8], mut p: usize) -> usize {
    while let Some(next) = is_escaped_json_ws_at(bytes, p) {
        p = next;
    }
    p
}

/// Skips horizontal ASCII whitespace and JSON-escaped whitespace (`\n`, `\r`, `\t`) on the
/// current physical line, returning `(next_pos, saw_escaped_newline)`.
fn skip_escaped_json_ws_on_line(bytes: &[u8], mut p: usize) -> (usize, bool) {
    let mut saw_escaped_newline = false;
    while p < bytes.len() {
        if matches!(bytes[p], b' ' | b'\t' | b'\r') {
            p += 1;
            continue;
        }
        if bytes[p] == b'\\' {
            match bytes.get(p + 1) {
                Some(b'n' | b'r') => {
                    saw_escaped_newline = true;
                    p += 2;
                    continue;
                }
                Some(b't') => {
                    p += 2;
                    continue;
                }
                _ => {}
            }
        }
        break;
    }
    (p, saw_escaped_newline)
}

fn skip_ws_for_json(bytes: &[u8], p: usize, escaped: bool) -> usize {
    if escaped {
        skip_escaped_json_ws(bytes, p)
    } else {
        skip_json_ws(bytes, p)
    }
}

/// Skips closing `}`/`]` delimiters and surrounding whitespace on the current physical line.
/// When `escaped` is true, also skips JSON-escaped `\n`/`\r`/`\t` and reports whether an escaped
/// newline (`\n` or `\r`) appeared after the final skipped closing delimiter.
fn skip_closing_delimiters(bytes: &[u8], mut q: usize, escaped: bool) -> (usize, bool) {
    let mut saw_escaped_newline = false;
    while q < bytes.len() {
        if matches!(bytes[q], b'}' | b']') {
            saw_escaped_newline = false;
            q += 1;
            continue;
        }
        if matches!(bytes[q], b' ' | b'\t' | b'\r') {
            q += 1;
            continue;
        }
        if escaped && bytes[q] == b'\\' {
            match bytes.get(q + 1) {
                Some(b'n' | b'r') => {
                    saw_escaped_newline = true;
                    q += 2;
                    continue;
                }
                Some(b't') => {
                    q += 2;
                    continue;
                }
                _ => {}
            }
        }
        break;
    }
    (q, saw_escaped_newline)
}

fn is_json_token_delimiter(byte: Option<u8>) -> bool {
    matches!(
        byte,
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
    )
}

fn is_json_token_delim_at(bytes: &[u8], pos: usize, escaped: bool) -> bool {
    is_json_token_delimiter(bytes.get(pos).copied())
        || (escaped && is_escaped_json_ws_at(bytes, pos).is_some())
}

fn scan_json_number_end(bytes: &[u8], mut p: usize, escaped: bool) -> Option<usize> {
    if bytes.get(p) == Some(&b'-') {
        p += 1;
    }
    match bytes.get(p) {
        Some(b'0') => p += 1,
        Some(b'1'..=b'9') => {
            p += 1;
            while bytes.get(p).is_some_and(u8::is_ascii_digit) {
                p += 1;
            }
        }
        _ => return None,
    }
    if bytes.get(p) == Some(&b'.') {
        p += 1;
        let frac_start = p;
        while bytes.get(p).is_some_and(u8::is_ascii_digit) {
            p += 1;
        }
        if p == frac_start {
            return None;
        }
    }
    if matches!(bytes.get(p), Some(b'e' | b'E')) {
        p += 1;
        if matches!(bytes.get(p), Some(b'+' | b'-')) {
            p += 1;
        }
        let exp_start = p;
        while bytes.get(p).is_some_and(u8::is_ascii_digit) {
            p += 1;
        }
        if p == exp_start {
            return None;
        }
    }
    is_json_token_delim_at(bytes, p, escaped).then_some(p)
}

/// Scans a raw JSON string starting at `bytes[pos] == b'"'` on the current line,
/// returning `end_pos` immediately after its closing unescaped `"`.
fn scan_json_string_end(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    let mut i = pos + 1;
    while i < bytes.len() {
        let c = bytes[i];
        if matches!(c, b'\r' | b'\n') {
            return None;
        }
        if c == b'\\' {
            let bs = count_backslashes(bytes, i);
            if bs % 2 == 1 {
                if i + bs >= bytes.len() || matches!(bytes[i + bs], b'\r' | b'\n') {
                    return None;
                }
                i += bs + 1;
            } else {
                i += bs;
            }
            continue;
        }
        if c == b'"' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Scans a JSON-escaped string starting at `\"` (`bytes[pos..pos+2] == b"\\\""`) on the
/// current line, returning `end_pos` immediately after its closing `\"` (`bs % 4 == 1`).
fn scan_escaped_json_string_end(bytes: &[u8], pos: usize) -> Option<usize> {
    if bytes.get(pos) != Some(&b'\\') || bytes.get(pos + 1) != Some(&b'"') {
        return None;
    }
    let mut i = pos + 2;
    while i < bytes.len() {
        let c = bytes[i];
        if matches!(c, b'\r' | b'\n' | b'"') {
            return None;
        }
        if c == b'\\' {
            let bs = count_backslashes(bytes, i);
            if bytes.get(i + bs) == Some(&b'"') {
                if bs % 4 == 3 {
                    i += bs + 1;
                    continue;
                }
                if bs % 4 == 1 {
                    return Some(i + bs + 1);
                }
                return None;
            }
            i += bs;
            continue;
        }
        i += 1;
    }
    None
}

fn is_json_string_start(bytes: &[u8], pos: usize, escaped: bool) -> bool {
    if escaped {
        bytes.get(pos) == Some(&b'\\') && bytes.get(pos + 1) == Some(&b'"')
    } else {
        bytes.get(pos) == Some(&b'"')
    }
}

fn scan_json_string_end_for_mode(bytes: &[u8], pos: usize, escaped: bool) -> Option<usize> {
    if escaped {
        scan_escaped_json_string_end(bytes, pos)
    } else {
        scan_json_string_end(bytes, pos)
    }
}

const MAX_JSON_TAIL_DEPTH: usize = 256;

/// Fail-closed sentinel stored in `in_double` / `in_single` when a lower-level quote
/// (`q_level < str_level`) appears inside a string element without closing an enclosing JSON
/// container. No `usize::trailing_ones()` can match `u32::MAX`, so no subsequent quote can
/// invert parity or expose an embedded `]`.
const POISONED_QUOTE_LEVEL: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonContainer {
    Object,
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonTailState {
    ExpectValue { allow_colon: bool },
    ExpectObjectKey,
    AfterValue,
}

/// Per-call memoization cache threaded through `redact_inline_request_secrets` so full-tail
/// JSON validation (to EOL/EOF/outer closing `"`) runs in strictly linear O(N) time with zero
/// fail-open bailouts.
#[derive(Default)]
struct JsonTailCache {
    /// Memoizes memoryless `stack.is_empty()` states of `validate_json_tail_after_delim`
    /// keyed by `(cur, state_tag)` where `state_tag` encodes `(state, escaped, in_ndjson_record)`.
    empty_stack_memo: HashMap<(usize, u8), bool>,
    /// Cached outcomes for `is_outer_json_closing_quote(bytes, quote_idx)`. Also populated with
    /// closing quotes of strings scanned during successful `escaped == false` tail validations.
    outer_quotes: HashMap<usize, bool>,
    /// Cached outcomes for `is_escaped_json_closing_quote(bytes, quote_idx)`. Also populated with
    /// closing quotes of strings scanned during successful `escaped == true` tail validations.
    escaped_quotes: HashMap<usize, bool>,
    /// Cached syntactically valid containers `(open_pos, escaped) -> (close_pos, rel_depth)`
    /// where `rel_depth >= 1` is the maximum container nesting depth including the container itself.
    valid_containers: HashMap<(usize, bool), (usize, usize)>,
    /// Cached syntactically invalid containers `(open_pos, escaped)` that failed without hitting
    /// `MAX_JSON_TAIL_DEPTH`.
    failed_containers: HashSet<(usize, bool)>,
}

fn json_tail_state_tag(state: JsonTailState, escaped: bool, in_ndjson_record: bool) -> u8 {
    let base = match state {
        JsonTailState::ExpectValue { allow_colon: false } => 0u8,
        JsonTailState::ExpectValue { allow_colon: true } => 1u8,
        JsonTailState::ExpectObjectKey => 2u8,
        JsonTailState::AfterValue => 3u8,
    };
    base | (u8::from(escaped) << 2) | (u8::from(in_ndjson_record) << 3)
}

/// Validates the complete JSON token sequence following `,`, `:`, or an escaped NDJSON record
/// boundary after a candidate closing quote all the way to EOL/EOF/outer closing `"`.
/// Uses an explicit iterative container stack bounded fail-closed by `MAX_JSON_TAIL_DEPTH` and
/// per-call memoization in `cache` so worst-case scanning stays strictly O(N) with zero fail-open
/// bailouts.
fn validate_json_tail_after_delim(
    bytes: &[u8],
    mut cur: usize,
    allow_colon: bool,
    escaped: bool,
    mut in_ndjson_record: bool,
    cache: &mut JsonTailCache,
) -> bool {
    let mut stack: Vec<(JsonContainer, usize, usize)> = Vec::new();
    let mut state = JsonTailState::ExpectValue { allow_colon };
    let mut visited_empty_stack: Vec<(usize, u8)> = Vec::new();
    let mut scanned_quotes: Vec<usize> = Vec::new();
    let mut hit_depth_limit = false;

    let result = loop {
        if stack.is_empty() {
            let key = (cur, json_tail_state_tag(state, escaped, in_ndjson_record));
            if let Some(&cached) = cache.empty_stack_memo.get(&key) {
                break cached;
            }
            visited_empty_stack.push(key);
        }

        match state {
            JsonTailState::ExpectObjectKey => {
                if !is_json_string_start(bytes, cur, escaped) {
                    break false;
                }
                let Some(key_end) = scan_json_string_end_for_mode(bytes, cur, escaped) else {
                    break false;
                };
                scanned_quotes.push(key_end - 1);
                let after_key = skip_ws_for_json(bytes, key_end, escaped);
                if bytes.get(after_key) != Some(&b':') {
                    break false;
                }
                cur = skip_ws_for_json(bytes, after_key + 1, escaped);
                state = JsonTailState::ExpectValue { allow_colon: false };
            }
            JsonTailState::ExpectValue { allow_colon } => {
                if is_json_string_start(bytes, cur, escaped) {
                    let Some(end) = scan_json_string_end_for_mode(bytes, cur, escaped) else {
                        break false;
                    };
                    scanned_quotes.push(end - 1);
                    let after = skip_ws_for_json(bytes, end, escaped);
                    if allow_colon && bytes.get(after) == Some(&b':') {
                        cur = skip_ws_for_json(bytes, after + 1, escaped);
                        state = JsonTailState::ExpectValue { allow_colon: false };
                        continue;
                    }
                    cur = after;
                    state = JsonTailState::AfterValue;
                    continue;
                }

                match bytes.get(cur) {
                    Some(b't')
                        if bytes[cur..].starts_with(b"true")
                            && is_json_token_delim_at(bytes, cur + 4, escaped) =>
                    {
                        cur = skip_ws_for_json(bytes, cur + 4, escaped);
                        state = JsonTailState::AfterValue;
                    }
                    Some(b'f')
                        if bytes[cur..].starts_with(b"false")
                            && is_json_token_delim_at(bytes, cur + 5, escaped) =>
                    {
                        cur = skip_ws_for_json(bytes, cur + 5, escaped);
                        state = JsonTailState::AfterValue;
                    }
                    Some(b'n')
                        if bytes[cur..].starts_with(b"null")
                            && is_json_token_delim_at(bytes, cur + 4, escaped) =>
                    {
                        cur = skip_ws_for_json(bytes, cur + 4, escaped);
                        state = JsonTailState::AfterValue;
                    }
                    Some(b'-' | b'0'..=b'9') => {
                        let Some(end) = scan_json_number_end(bytes, cur, escaped) else {
                            break false;
                        };
                        cur = skip_ws_for_json(bytes, end, escaped);
                        state = JsonTailState::AfterValue;
                    }
                    Some(b'{' | b'[') => {
                        if cache.failed_containers.contains(&(cur, escaped)) {
                            break false;
                        }
                        if let Some(&(close_pos, rel_depth)) =
                            cache.valid_containers.get(&(cur, escaped))
                        {
                            if stack.len() + rel_depth > MAX_JSON_TAIL_DEPTH {
                                hit_depth_limit = true;
                                break false;
                            }
                            if let Some(parent) = stack.last_mut() {
                                parent.2 = parent.2.max(rel_depth);
                            }
                            if stack.is_empty() && in_ndjson_record {
                                let (q, saw_escaped_nl) =
                                    skip_escaped_json_ws_on_line(bytes, close_pos + 1);
                                match bytes.get(q) {
                                    None | Some(b'\n') => break true,
                                    Some(b'"') if escaped => {
                                        break is_outer_json_closing_quote(bytes, q, cache);
                                    }
                                    Some(b'{' | b'[') if escaped && saw_escaped_nl => {
                                        cur = q;
                                        state = JsonTailState::ExpectValue { allow_colon: false };
                                    }
                                    _ => break false,
                                }
                            } else {
                                cur = skip_ws_for_json(bytes, close_pos + 1, escaped);
                                state = JsonTailState::AfterValue;
                            }
                            continue;
                        }
                        if stack.len() >= MAX_JSON_TAIL_DEPTH {
                            hit_depth_limit = true;
                            break false;
                        }
                        let is_object = bytes[cur] == b'{';
                        let next = skip_ws_for_json(bytes, cur + 1, escaped);
                        stack.push((
                            if is_object {
                                JsonContainer::Object
                            } else {
                                JsonContainer::Array
                            },
                            cur,
                            0,
                        ));
                        cur = next;
                        if (is_object && bytes.get(next) == Some(&b'}'))
                            || (!is_object && bytes.get(next) == Some(&b']'))
                        {
                            state = JsonTailState::AfterValue;
                        } else if is_object {
                            state = JsonTailState::ExpectObjectKey;
                        } else {
                            state = JsonTailState::ExpectValue { allow_colon: false };
                        }
                    }
                    _ => break false,
                }
            }
            JsonTailState::AfterValue => match stack.last().map(|&(kind, _, _)| kind) {
                Some(JsonContainer::Object) => match bytes.get(cur) {
                    Some(b'}') => {
                        if let Some((_, open_pos, max_child_depth)) = stack.pop() {
                            let rel_depth = max_child_depth + 1;
                            cache
                                .valid_containers
                                .insert((open_pos, escaped), (cur, rel_depth));
                            if let Some(parent) = stack.last_mut() {
                                parent.2 = parent.2.max(rel_depth);
                            }
                        }
                        if stack.is_empty() && in_ndjson_record {
                            let (q, saw_escaped_nl) = skip_escaped_json_ws_on_line(bytes, cur + 1);
                            match bytes.get(q) {
                                None | Some(b'\n') => break true,
                                Some(b'"') if escaped => {
                                    break is_outer_json_closing_quote(bytes, q, cache);
                                }
                                Some(b'{' | b'[') if escaped && saw_escaped_nl => {
                                    cur = q;
                                    state = JsonTailState::ExpectValue { allow_colon: false };
                                }
                                _ => break false,
                            }
                        } else {
                            cur = skip_ws_for_json(bytes, cur + 1, escaped);
                        }
                    }
                    Some(b',') => {
                        cur = skip_ws_for_json(bytes, cur + 1, escaped);
                        state = JsonTailState::ExpectObjectKey;
                    }
                    _ => break false,
                },
                Some(JsonContainer::Array) => match bytes.get(cur) {
                    Some(b']') => {
                        if let Some((_, open_pos, max_child_depth)) = stack.pop() {
                            let rel_depth = max_child_depth + 1;
                            cache
                                .valid_containers
                                .insert((open_pos, escaped), (cur, rel_depth));
                            if let Some(parent) = stack.last_mut() {
                                parent.2 = parent.2.max(rel_depth);
                            }
                        }
                        if stack.is_empty() && in_ndjson_record {
                            let (q, saw_escaped_nl) = skip_escaped_json_ws_on_line(bytes, cur + 1);
                            match bytes.get(q) {
                                None | Some(b'\n') => break true,
                                Some(b'"') if escaped => {
                                    break is_outer_json_closing_quote(bytes, q, cache);
                                }
                                Some(b'{' | b'[') if escaped && saw_escaped_nl => {
                                    cur = q;
                                    state = JsonTailState::ExpectValue { allow_colon: false };
                                }
                                _ => break false,
                            }
                        } else {
                            cur = skip_ws_for_json(bytes, cur + 1, escaped);
                        }
                    }
                    Some(b',') => {
                        cur = skip_ws_for_json(bytes, cur + 1, escaped);
                        state = JsonTailState::ExpectValue { allow_colon: false };
                    }
                    _ => break false,
                },
                None => match bytes.get(cur) {
                    None => break true,
                    Some(b'}' | b']') => {
                        let (q, saw_escaped_nl) = skip_closing_delimiters(bytes, cur + 1, escaped);
                        match bytes.get(q) {
                            None | Some(b'\n') => break true,
                            Some(b'"') if escaped => {
                                break is_outer_json_closing_quote(bytes, q, cache);
                            }
                            Some(b'{' | b'[') if escaped && saw_escaped_nl => {
                                in_ndjson_record = true;
                                cur = q;
                                state = JsonTailState::ExpectValue { allow_colon: false };
                            }
                            Some(b',') => {
                                cur = skip_ws_for_json(bytes, q + 1, escaped);
                                state = JsonTailState::ExpectValue { allow_colon: true };
                            }
                            _ => break false,
                        }
                    }
                    Some(b',') => {
                        cur = skip_ws_for_json(bytes, cur + 1, escaped);
                        state = JsonTailState::ExpectValue { allow_colon: true };
                    }
                    _ => break false,
                },
            },
        }
    };

    for key in visited_empty_stack {
        cache.empty_stack_memo.insert(key, result);
    }
    if result {
        let target = if escaped {
            &mut cache.escaped_quotes
        } else {
            &mut cache.outer_quotes
        };
        for q in scanned_quotes {
            target.insert(q, true);
        }
    } else if !hit_depth_limit {
        for &(_, open_pos, _) in &stack {
            cache.failed_containers.insert((open_pos, escaped));
        }
    }
    result
}

/// Detects when an unescaped `"` inside a truncated unquoted header array is actually closing
/// an enclosing JSON string (compact or pretty-printed objects, arrays, or object keys)
/// rather than opening a raw array string element.
fn is_outer_json_closing_quote(bytes: &[u8], quote_idx: usize, cache: &mut JsonTailCache) -> bool {
    if let Some(&cached) = cache.outer_quotes.get(&quote_idx) {
        return cached;
    }
    let p = skip_horizontal_ws(bytes, quote_idx + 1);
    let result = match bytes.get(p) {
        None | Some(b'\n') => true,
        Some(b'}' | b']') => {
            let (q, _) = skip_closing_delimiters(bytes, p + 1, false);
            match bytes.get(q) {
                None | Some(b'\n') => true,
                Some(b',') => validate_json_tail_after_delim(
                    bytes,
                    skip_json_ws(bytes, q + 1),
                    true,
                    false,
                    false,
                    cache,
                ),
                _ => false,
            }
        }
        Some(b',') => validate_json_tail_after_delim(
            bytes,
            skip_json_ws(bytes, p + 1),
            true,
            false,
            false,
            cache,
        ),
        Some(b':') => validate_json_tail_after_delim(
            bytes,
            skip_json_ws(bytes, p + 1),
            false,
            false,
            false,
            cache,
        ),
        _ => false,
    };
    cache.outer_quotes.insert(quote_idx, result);
    result
}

/// Escaped-JSON analogue of `is_outer_json_closing_quote`: detects when `\"` (with `quote_idx`
/// pointing at the `"` byte) closes an enclosing JSON-escaped string (double-serialized JSON,
/// double-serialized NDJSON, or standalone escaped-JSON fragments) rather than opening an
/// escaped array string element.
fn is_escaped_json_closing_quote(
    bytes: &[u8],
    quote_idx: usize,
    cache: &mut JsonTailCache,
) -> bool {
    if let Some(&cached) = cache.escaped_quotes.get(&quote_idx) {
        return cached;
    }
    let (p, saw_escaped_nl_before) = skip_escaped_json_ws_on_line(bytes, quote_idx + 1);
    let result = match bytes.get(p) {
        None | Some(b'\n') => true,
        Some(b'"') => is_outer_json_closing_quote(bytes, p, cache),
        Some(b'{' | b'[') if saw_escaped_nl_before => {
            validate_json_tail_after_delim(bytes, p, false, true, true, cache)
        }
        Some(b'}' | b']') => {
            let (q, saw_escaped_nl) = skip_closing_delimiters(bytes, p + 1, true);
            match bytes.get(q) {
                None | Some(b'\n') => true,
                Some(b'"') => is_outer_json_closing_quote(bytes, q, cache),
                Some(b'{' | b'[') if saw_escaped_nl => {
                    validate_json_tail_after_delim(bytes, q, false, true, true, cache)
                }
                Some(b',') => validate_json_tail_after_delim(
                    bytes,
                    skip_escaped_json_ws(bytes, q + 1),
                    true,
                    true,
                    false,
                    cache,
                ),
                _ => false,
            }
        }
        Some(b',') => validate_json_tail_after_delim(
            bytes,
            skip_escaped_json_ws(bytes, p + 1),
            true,
            true,
            false,
            cache,
        ),
        Some(b':') => validate_json_tail_after_delim(
            bytes,
            skip_escaped_json_ws(bytes, p + 1),
            false,
            true,
            false,
            cache,
        ),
        _ => false,
    };
    cache.escaped_quotes.insert(quote_idx, result);
    result
}

/// Scans a bracketed JSON array starting at `bytes[start] == b'['`, respecting quoted/escaped
/// strings at any JSON serialization level and nested brackets/braces in strictly linear O(N) time.
///
/// Returns `Some(JsonArrayScan)` when a balanced array (or a truncated JSON array bounded by
/// `\r`/`\n`/`}`/enclosing JSON closing quote/EOF) is found.
fn scan_json_array_end(
    bytes: &[u8],
    start: usize,
    key_quote: Option<HeaderQuote>,
    in_enclosing_double: bool,
    in_enclosing_escaped_double: bool,
    json_tail_cache: &mut JsonTailCache,
) -> Option<JsonArrayScan> {
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let allow_single_strings = key_quote == Some(HeaderQuote::Single);
    let mut idx = start + 1;
    let mut bracket_depth = 1usize;
    let mut brace_depth = 0usize;
    // When inside a double-quoted or single-quoted string element, stores its JSON escaping level
    // (`0` for `"`, `1` for `\"`, `2` for `\\\"`, `3` for `\\\\\\\"`, i.e., `bs.trailing_ones()`),
    // or `POISONED_QUOTE_LEVEL` when a lower-level quote failed to close an enclosing JSON string.
    let mut in_double: Option<u32> = None;
    let mut in_single: Option<u32> = None;
    let mut has_content = false;
    let mut structured = false;
    // Inside a valid outer JSON string (`"..."`), the very first even-backslash `"` must close it.
    // Inside a valid enclosing single-escaped JSON string (`\"...\"`), the very first `bs % 4 == 1`
    // quote must close it. Once a candidate fails validation, disable further checks so scanning
    // remains strictly linear O(N).
    let mut can_close_outer_double = key_quote.is_none() && in_enclosing_double;
    let mut can_close_escaped_double = key_quote.is_none() && in_enclosing_escaped_double;

    let truncated = |end: usize, has_content: bool, structured: bool| -> Option<JsonArrayScan> {
        if key_quote.is_some() || structured {
            Some(JsonArrayScan {
                end,
                has_content,
                closed: false,
                structured,
            })
        } else {
            None
        }
    };

    while idx < bytes.len() {
        let c = bytes[idx];
        if let Some(str_level) = in_double {
            if matches!(c, b'\r' | b'\n') {
                return truncated(idx, has_content, structured);
            }
            if c == b'\\' {
                let bs = count_backslashes(bytes, idx);
                if bytes.get(idx + bs) == Some(&b'"') {
                    let q_level = bs.trailing_ones();
                    if q_level > str_level {
                        idx += bs + 1;
                        continue;
                    }
                    if q_level == str_level {
                        in_double = None;
                        idx += bs + 1;
                        continue;
                    }
                    if q_level == 0 {
                        if key_quote == Some(HeaderQuote::EscapedDouble) {
                            return truncated(idx + bs, has_content, structured);
                        }
                        if can_close_outer_double {
                            if is_outer_json_closing_quote(bytes, idx + bs, json_tail_cache) {
                                return truncated(idx + bs, has_content, structured);
                            }
                            can_close_outer_double = false;
                        }
                    } else if q_level == 1 && can_close_escaped_double {
                        if is_escaped_json_closing_quote(bytes, idx + bs, json_tail_cache) {
                            return truncated(idx + bs - 1, has_content, structured);
                        }
                        can_close_escaped_double = false;
                    }
                    // `q_level < str_level` did not close an enclosing JSON string: poison the
                    // string level fail-closed so no subsequent quote can invert parity and expose `]`.
                    in_double = Some(POISONED_QUOTE_LEVEL);
                    idx += bs + 1;
                    continue;
                }
                idx += bs;
                continue;
            }
            if c == b'"' {
                if str_level == 0 {
                    in_double = None;
                    idx += 1;
                    continue;
                }
                if key_quote == Some(HeaderQuote::EscapedDouble) {
                    return truncated(idx, has_content, structured);
                }
                if can_close_outer_double {
                    if is_outer_json_closing_quote(bytes, idx, json_tail_cache) {
                        return truncated(idx, has_content, structured);
                    }
                    can_close_outer_double = false;
                }
                in_double = Some(POISONED_QUOTE_LEVEL);
            }
            idx += 1;
            continue;
        }
        if let Some(str_level) = in_single {
            if matches!(c, b'\r' | b'\n') {
                return truncated(idx, has_content, structured);
            }
            if c == b'\\' {
                let bs = count_backslashes(bytes, idx);
                if bytes.get(idx + bs) == Some(&b'\'') {
                    let q_level = bs.trailing_ones();
                    if q_level > str_level {
                        idx += bs + 1;
                        continue;
                    }
                    if q_level == str_level {
                        in_single = None;
                        idx += bs + 1;
                        continue;
                    }
                    in_single = Some(POISONED_QUOTE_LEVEL);
                    idx += bs + 1;
                    continue;
                }
                idx += bs;
                continue;
            }
            if c == b'\'' {
                if str_level == 0 {
                    in_single = None;
                } else {
                    in_single = Some(POISONED_QUOTE_LEVEL);
                }
            }
            idx += 1;
            continue;
        }

        match key_quote {
            Some(HeaderQuote::EscapedDouble) => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bytes.get(idx + bs) == Some(&b'"') {
                        let q_level = bs.trailing_ones();
                        if q_level == 0 {
                            return truncated(idx + bs, has_content, structured);
                        }
                        in_double = Some(q_level);
                        has_content = true;
                        structured = true;
                        idx += bs + 1;
                        continue;
                    }
                    if bs % 2 == 1 && matches!(bytes.get(idx + bs), Some(b'n' | b'r' | b't')) {
                        if bs > 1 {
                            has_content = true;
                        }
                        idx += bs + 1;
                        continue;
                    }
                    has_content = true;
                    idx += bs;
                    continue;
                }
                if c == b'"' {
                    return truncated(idx, has_content, structured);
                }
            }
            Some(HeaderQuote::Double | HeaderQuote::Single) => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bytes.get(idx + bs) == Some(&b'"') {
                        in_double = Some(bs.trailing_ones());
                        has_content = true;
                        structured = true;
                        idx += bs + 1;
                        continue;
                    }
                    if allow_single_strings && bytes.get(idx + bs) == Some(&b'\'') {
                        in_single = Some(bs.trailing_ones());
                        has_content = true;
                        structured = true;
                        idx += bs + 1;
                        continue;
                    }
                    has_content = true;
                    idx += bs;
                    continue;
                }
                if c == b'"' {
                    in_double = Some(0);
                    has_content = true;
                    structured = true;
                    idx += 1;
                    continue;
                }
                if allow_single_strings && c == b'\'' {
                    in_single = Some(0);
                    has_content = true;
                    structured = true;
                    idx += 1;
                    continue;
                }
            }
            None => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, idx);
                    if bytes.get(idx + bs) == Some(&b'"') {
                        let q_level = bs.trailing_ones();
                        if q_level == 0 {
                            if can_close_outer_double {
                                if is_outer_json_closing_quote(bytes, idx + bs, json_tail_cache) {
                                    return truncated(idx + bs, has_content, structured);
                                }
                                can_close_outer_double = false;
                            }
                            has_content = true;
                            idx += bs;
                            continue;
                        }
                        if q_level == 1 && can_close_escaped_double {
                            if is_escaped_json_closing_quote(bytes, idx + bs, json_tail_cache) {
                                return truncated(idx + bs - 1, has_content, structured);
                            }
                            can_close_escaped_double = false;
                        }
                        in_double = Some(q_level);
                        has_content = true;
                        structured = true;
                        idx += bs + 1;
                        continue;
                    }
                    if bs % 2 == 1 && matches!(bytes.get(idx + bs), Some(b'n' | b'r' | b't')) {
                        if bs > 1 {
                            has_content = true;
                        }
                        idx += bs + 1;
                        continue;
                    }
                    if bs % 4 == 2
                        && in_enclosing_escaped_double
                        && matches!(bytes.get(idx + bs), Some(b'n' | b'r' | b't'))
                    {
                        if bs > 2 {
                            has_content = true;
                        }
                        idx += bs + 1;
                        continue;
                    }
                    has_content = true;
                    idx += bs;
                    continue;
                }
                if c == b'"' {
                    if can_close_outer_double {
                        if is_outer_json_closing_quote(bytes, idx, json_tail_cache) {
                            return truncated(idx, has_content, structured);
                        }
                        can_close_outer_double = false;
                    }
                    in_double = Some(0);
                    has_content = true;
                    structured = true;
                    idx += 1;
                    continue;
                }
            }
        }

        if !c.is_ascii_whitespace() && c != b']' {
            has_content = true;
        }

        match c {
            b'[' => {
                bracket_depth += 1;
                structured = true;
            }
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    return Some(JsonArrayScan {
                        end: idx + 1,
                        has_content,
                        closed: true,
                        structured,
                    });
                }
            }
            b'{' => {
                brace_depth += 1;
                structured = true;
            }
            b'}' => {
                if let Some(next) = brace_depth.checked_sub(1) {
                    brace_depth = next;
                } else {
                    return truncated(idx, has_content, structured);
                }
            }
            b',' => structured = true,
            b'\r' | b'\n' if key_quote.is_none() => {
                return truncated(idx, has_content, structured);
            }
            _ => {}
        }
        idx += 1;
    }

    truncated(idx, has_content, structured)
}

/// Scans to the end of a quoted value, skipping escaped quotes (`\"`, `\'`, and `\\\"`
/// inside JSON-escaped strings).
fn scan_quoted_value_end(bytes: &[u8], val_start: usize, quote: HeaderQuote) -> usize {
    let mut val_end = val_start;
    while val_end < bytes.len() {
        let c = bytes[val_end];
        if matches!(c, b'\r' | b'\n') {
            break;
        }
        match quote {
            HeaderQuote::Double => {
                if c == b'\\'
                    && val_end + 1 < bytes.len()
                    && !matches!(bytes[val_end + 1], b'\r' | b'\n')
                {
                    val_end += 2;
                    continue;
                }
                if c == b'"' {
                    break;
                }
                val_end += 1;
            }
            HeaderQuote::Single => {
                if c == b'\\'
                    && val_end + 1 < bytes.len()
                    && !matches!(bytes[val_end + 1], b'\r' | b'\n')
                {
                    val_end += 2;
                    continue;
                }
                if c == b'\'' {
                    break;
                }
                val_end += 1;
            }
            HeaderQuote::EscapedDouble => {
                if c == b'\\' {
                    let bs = count_backslashes(bytes, val_end);
                    if bytes.get(val_end + bs) == Some(&b'"') {
                        if bs % 4 == 3 {
                            // Escaped quote inside a JSON-escaped string (e.g. `\\\"`).
                            val_end += bs + 1;
                            continue;
                        }
                        if bs % 4 == 1 {
                            // Closing `\"` preceded by `bs - 1` escaped backslashes.
                            val_end += bs - 1;
                            break;
                        }
                        // Even backslashes before an unescaped `"`: outer string ended.
                        val_end += bs;
                        break;
                    }
                    if bs == 1
                        && val_end + 1 < bytes.len()
                        && !matches!(bytes[val_end + 1], b'\r' | b'\n')
                    {
                        val_end += 2;
                    } else {
                        val_end += bs;
                    }
                    continue;
                }
                if c == b'"' {
                    break;
                }
                val_end += 1;
            }
        }
    }
    val_end
}

fn match_sensitive_header(
    bytes: &[u8],
    i: usize,
    quote_tracker: &mut LineQuoteTracker,
    json_tail_cache: &mut JsonTailCache,
) -> Option<(usize, usize, &'static str)> {
    if !is_header_boundary_before(bytes, i) {
        return None;
    }
    let mut name_end = i;
    while name_end < bytes.len() && name_end - i < 128 && is_key_byte(bytes[name_end]) {
        name_end += 1;
    }
    if name_end == i || !is_sensitive_header_name(&bytes[i..name_end]) {
        return None;
    }
    let opening_quote = opening_quote_before(bytes, i);
    let (mut pos, quoted_key) = match opening_quote {
        Some(expected) => {
            let (after, closing) = consume_opening_quote(bytes, name_end);
            if closing == Some(expected) {
                (after, Some(expected))
            } else {
                // Opening quote belonged to an enclosing string (e.g. `{"log": "x-api-key: val"}`).
                (name_end, None)
            }
        }
        None => (name_end, None),
    };
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b':' {
        return None;
    }
    pos += 1;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    let (val_start, quote) = consume_opening_quote(bytes, pos);
    if quote.is_none() && quoted_key.is_some() && bytes.get(val_start) == Some(&b'{') {
        return None;
    }
    let mut unquoted_scan_start = val_start;
    if quote.is_none() && bytes.get(val_start) == Some(&b'[') {
        if quoted_key.is_some() {
            let scan =
                scan_json_array_end(bytes, val_start, quoted_key, false, false, json_tail_cache)?;
            if !scan.has_content || is_redacted_placeholder(&bytes[val_start..scan.end]) {
                return None;
            }
            return Some((
                val_start,
                scan.end,
                redacted_replacement_for_array(quoted_key),
            ));
        }
        quote_tracker.advance_to(bytes, i);
        if let Some(scan) = scan_json_array_end(
            bytes,
            val_start,
            None,
            quote_tracker.in_json_double,
            quote_tracker.in_json_escaped_double,
            json_tail_cache,
        ) {
            if is_redacted_placeholder(&bytes[val_start..scan.end]) {
                return None;
            }
            if !scan.closed || scan.structured {
                if !scan.has_content {
                    return None;
                }
                return Some((val_start, scan.end, REDACTED));
            }
            let mut after = scan.end;
            while after < bytes.len() && matches!(bytes[after], b' ' | b'\t') {
                after += 1;
            }
            let delimited = after == bytes.len()
                || matches!(bytes[after], b'\r' | b'\n' | b',' | b';' | b'}' | b'"')
                || (bytes[after] == b'\\' && {
                    let bs = count_backslashes(bytes, after);
                    (bs % 2 == 1 && matches!(bytes.get(after + bs), Some(b'n' | b'r')))
                        || (bs % 4 != 3 && bytes.get(after + bs) == Some(&b'"'))
                });
            if delimited {
                if !scan.has_content {
                    return None;
                }
                return Some((val_start, scan.end, REDACTED));
            }
            // Non-structured balanced bracket prefix followed by more header text
            // (e.g. `Authorization: [tag] real-secret`): continue unquoted scanning
            // from after `]` while still replacing from `val_start`.
            unquoted_scan_start = scan.end;
        }
    }
    let val_end = if let Some(q) = quote {
        scan_quoted_value_end(bytes, val_start, q)
    } else {
        let mut end = unquoted_scan_start;
        let mut open_brackets = 0usize;
        while end < bytes.len() {
            let c = bytes[end];
            if matches!(c, b'\r' | b'\n') {
                break;
            }
            if c == b'\\' {
                match scan_unquoted_backslash_run(bytes, end, false) {
                    BackslashScan::Advance(next) => {
                        end = next;
                        continue;
                    }
                    BackslashScan::StopAt(stop) => {
                        end = stop;
                        break;
                    }
                }
            }
            if c == b'[' {
                open_brackets += 1;
            } else if c == b']' {
                if let Some(next) = open_brackets.checked_sub(1) {
                    open_brackets = next;
                } else {
                    break;
                }
            } else if matches!(c, b'"' | b'}') {
                break;
            }
            end += 1;
        }
        while end > val_start && matches!(bytes[end - 1], b' ' | b'\t' | b',' | b';') {
            end -= 1;
        }
        end
    };
    if val_end <= val_start || is_redacted_placeholder(&bytes[val_start..val_end]) {
        return None;
    }
    Some((val_start, val_end, REDACTED))
}

/// Redacts bare/camelCase sensitive JSON key-value pairs inside text blobs (both normal and
/// JSON-escaped `\"key\": \"value\"`), preserving JSON Schema objects and harmless prose.
fn match_sensitive_json_kv(
    bytes: &[u8],
    i: usize,
    json_tail_cache: &mut JsonTailCache,
) -> Option<(usize, usize, &'static str)> {
    if !is_header_boundary_before(bytes, i) {
        return None;
    }
    let mut name_end = i;
    while name_end < bytes.len() && name_end - i < 128 && is_key_byte(bytes[name_end]) {
        name_end += 1;
    }
    if name_end == i {
        return None;
    }
    let key_str = std::str::from_utf8(&bytes[i..name_end]).ok()?;
    if !is_sensitive_json_key(key_str) {
        return None;
    }
    let key_quote = opening_quote_before(bytes, i);
    let mut pos = match key_quote {
        Some(HeaderQuote::EscapedDouble) => {
            if bytes.get(name_end) == Some(&b'\\') && bytes.get(name_end + 1) == Some(&b'"') {
                name_end + 2
            } else {
                return None;
            }
        }
        Some(HeaderQuote::Double) => {
            if bytes.get(name_end) == Some(&b'"') {
                name_end + 1
            } else {
                return None;
            }
        }
        Some(HeaderQuote::Single) => {
            if bytes.get(name_end) == Some(&b'\'') {
                name_end + 1
            } else {
                return None;
            }
        }
        None => name_end,
    };
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b':' {
        return None;
    }
    pos += 1;
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    let (val_start, val_quote) = consume_opening_quote(bytes, pos);
    // For unquoted keys (e.g. JS/YAML `apiKey: "secret"`), require a quoted value so prose
    // like `secret: keep it safe` is never misclassified.
    if key_quote.is_none() && val_quote.is_none() {
        return None;
    }
    if val_quote.is_none() && key_quote.is_some() && bytes.get(val_start) == Some(&b'[') {
        let scan = scan_json_array_end(bytes, val_start, key_quote, false, false, json_tail_cache)?;
        if !scan.has_content || is_redacted_placeholder(&bytes[val_start..scan.end]) {
            return None;
        }
        return Some((
            val_start,
            scan.end,
            redacted_replacement_for_array(key_quote),
        ));
    }
    let val_end = if let Some(q) = val_quote {
        scan_quoted_value_end(bytes, val_start, q)
    } else {
        if bytes.get(val_start) == Some(&b'{') {
            return None;
        }
        let mut end = val_start;
        while end < bytes.len() {
            let c = bytes[end];
            if c.is_ascii_whitespace()
                || matches!(c, b',' | b'}' | b']' | b')' | b';' | b'"' | b'\'')
            {
                break;
            }
            if c == b'\\' {
                match scan_unquoted_backslash_run(bytes, end, true) {
                    BackslashScan::Advance(next) => {
                        end = next;
                        continue;
                    }
                    BackslashScan::StopAt(stop) => {
                        end = stop;
                        break;
                    }
                }
            }
            end += 1;
        }
        let slice = &bytes[val_start..end];
        if slice.eq_ignore_ascii_case(b"null")
            || slice.eq_ignore_ascii_case(b"true")
            || slice.eq_ignore_ascii_case(b"false")
        {
            return None;
        }
        end
    };
    if val_end == val_start || is_redacted_placeholder(&bytes[val_start..val_end]) {
        return None;
    }
    Some((val_start, val_end, REDACTED))
}

fn scan_unquoted_assignment_end(bytes: &[u8], val_start: usize) -> usize {
    let mut val_end = val_start;
    let mut open_brackets = 0usize;
    while val_end < bytes.len() {
        let c = bytes[val_end];
        if c.is_ascii_whitespace()
            || matches!(
                c,
                b'&' | b'#' | b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b'}' | b',' | b';'
            )
        {
            break;
        }
        if c == b'[' {
            open_brackets += 1;
        } else if c == b']' {
            if let Some(next) = open_brackets.checked_sub(1) {
                open_brackets = next;
            } else {
                break;
            }
        }
        if c == b'\\' {
            match scan_unquoted_backslash_run(bytes, val_end, true) {
                BackslashScan::Advance(next) => {
                    val_end = next;
                    continue;
                }
                BackslashScan::StopAt(stop) => {
                    val_end = stop;
                    break;
                }
            }
        }
        val_end += 1;
    }
    val_end
}

fn match_sensitive_query_param(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    let prev = i.checked_sub(1).map(|idx| bytes[idx])?;
    if !matches!(prev, b'?' | b'&' | b'#') {
        return None;
    }
    let rest = &bytes[i..];
    let param = SENSITIVE_QUERY_PARAMS.iter().find(|name| {
        rest.len() > name.len()
            && rest[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            && rest[name.len()] == b'='
    })?;
    let val_start = i + param.len() + 1;
    let val_end = scan_unquoted_assignment_end(bytes, val_start);
    if val_end == val_start || is_redacted_placeholder(&bytes[val_start..val_end]) {
        return None;
    }
    Some((val_start, val_end, REDACTED))
}

/// Redacts standalone `.env` / `KEY=VALUE` assignments without requiring `?`, `&`, or `#`.
fn match_sensitive_env_assignment(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    if !is_header_boundary_before(bytes, i) {
        return None;
    }
    let mut name_end = i;
    while name_end < bytes.len() && name_end - i < 128 && is_key_byte(bytes[name_end]) {
        name_end += 1;
    }
    if name_end == i
        || bytes.get(name_end) != Some(&b'=')
        || bytes.get(name_end + 1) == Some(&b'=')
        || !is_sensitive_env_assignment_name(&bytes[i..name_end])
    {
        return None;
    }
    let (val_start, quote) = consume_opening_quote(bytes, name_end + 1);
    let val_end = if let Some(q) = quote {
        scan_quoted_value_end(bytes, val_start, q)
    } else {
        let end = scan_unquoted_assignment_end(bytes, val_start);
        let slice = &bytes[val_start..end];
        if slice.eq_ignore_ascii_case(b"null")
            || slice.eq_ignore_ascii_case(b"true")
            || slice.eq_ignore_ascii_case(b"false")
        {
            return None;
        }
        end
    };
    if val_end == val_start || is_redacted_placeholder(&bytes[val_start..val_end]) {
        return None;
    }
    Some((val_start, val_end, REDACTED))
}

fn match_url_credentials(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    let authority = bytes[i..].strip_prefix(b"://")?;
    let length = authority
        .iter()
        .take(512)
        .position(|b| {
            b.is_ascii_whitespace()
                || matches!(
                    b,
                    b'/' | b'?' | b'#' | b'"' | b'\'' | b'`' | b')' | b'<' | b'>'
                )
        })
        .unwrap_or(authority.len().min(512));
    let at = authority[..length].iter().rposition(|b| *b == b'@')?;
    let login = &authority[..at];
    if login.is_empty() || login == REDACTED.as_bytes() {
        return None;
    }
    let scheme_start = bytes[..i]
        .iter()
        .rposition(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'+' | b'-' | b'.'))
        .map_or(0, |idx| idx + 1);
    let scheme = &bytes[scheme_start..i];
    let is_web_or_ws = scheme.eq_ignore_ascii_case(b"http")
        || scheme.eq_ignore_ascii_case(b"https")
        || scheme.eq_ignore_ascii_case(b"ws")
        || scheme.eq_ignore_ascii_case(b"wss");
    (is_web_or_ws || login.contains(&b':')).then_some((i + 3, i + 3 + at, REDACTED))
}

fn match_bearer_or_basic(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    if !is_word_boundary_before(bytes, i) {
        return None;
    }
    let rest = &bytes[i..];
    let (scheme_len, is_basic) = if rest.len() > 7
        && rest[..6].eq_ignore_ascii_case(b"bearer")
        && matches!(rest[6], b' ' | b'\t')
    {
        (6usize, false)
    } else if rest.len() > 6
        && rest[..5].eq_ignore_ascii_case(b"basic")
        && matches!(rest[5], b' ' | b'\t')
    {
        (5usize, true)
    } else {
        return None;
    };

    let mut token_start = i + scheme_len;
    while token_start < bytes.len() && matches!(bytes[token_start], b' ' | b'\t') {
        token_start += 1;
    }
    let mut token_end = token_start;
    while token_end < bytes.len() && is_bearer_token_char(bytes[token_end]) {
        token_end += 1;
    }
    while token_end > token_start && bytes[token_end - 1] == b'.' {
        token_end -= 1;
    }
    let token = &bytes[token_start..token_end];
    if token.is_empty() || token == REDACTED_TOKEN.as_bytes() || token == REDACTED.as_bytes() {
        return None;
    }
    let should_redact = if is_basic {
        looks_like_basic_credential(token)
    } else {
        looks_like_bearer_secret(token)
    };
    should_redact.then_some((token_start, token_end, REDACTED_TOKEN))
}

fn is_title_case_word(token: &[u8]) -> bool {
    token.len() >= 2
        && token[0].is_ascii_uppercase()
        && token[1..].iter().all(u8::is_ascii_lowercase)
}

fn looks_like_bearer_secret(token: &[u8]) -> bool {
    if token.len() < 4 {
        return false;
    }
    if token.len() >= 16 {
        return true;
    }
    !is_title_case_word(token) && has_mixed_token_chars(token)
}

fn looks_like_basic_credential(token: &[u8]) -> bool {
    if token.len() < 4 {
        return false;
    }
    let all_b64 = token
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'));
    all_b64 && (token.len() >= 16 || (!is_title_case_word(token) && has_mixed_token_chars(token)))
}

fn has_mixed_token_chars(token: &[u8]) -> bool {
    let mut has_digit = false;
    let mut has_punct = false;
    let mut has_upper = false;
    let mut has_lower = false;
    for &b in token {
        if b.is_ascii_digit() {
            has_digit = true;
        } else if b.is_ascii_uppercase() {
            has_upper = true;
        } else if b.is_ascii_lowercase() {
            has_lower = true;
        } else {
            has_punct = true;
        }
    }
    has_digit || has_punct || (has_upper && has_lower)
}

fn match_secret_prefix_or_jwt(bytes: &[u8], i: usize) -> Option<(usize, usize, &'static str)> {
    if !is_word_boundary_before(bytes, i) {
        return None;
    }
    let rest = &bytes[i..];

    // AWS access key IDs (`AKIA...`, `ASIA...`).
    if rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") {
        let start = i + 4;
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_uppercase() || bytes[end].is_ascii_digit())
        {
            end += 1;
        }
        let trailing_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if end - start >= 16 && trailing_ok {
            return Some((i, end, REDACTED_SECRET));
        }
    }

    // JWTs (`eyJ<header>.eyJ<payload>.<sig>`).
    if rest.starts_with(b"eyJ") {
        let header = rest
            .iter()
            .take(4096)
            .take_while(|b| is_key_byte(**b))
            .count();
        if header >= 10 && rest[header..].starts_with(b".eyJ") {
            let payload_len = rest[header + 1..]
                .iter()
                .take(4096)
                .take_while(|b| is_key_byte(**b))
                .count();
            let dot2 = header + 1 + payload_len;
            if rest.get(dot2) == Some(&b'.') {
                let sig_len = rest[dot2 + 1..]
                    .iter()
                    .take(4096)
                    .take_while(|b| is_key_byte(**b))
                    .count();
                return Some((i, i + dot2 + 1 + sig_len, REDACTED_SECRET));
            }
        }
        return None;
    }

    let (prefix, minimum, allow_dot) = SECRET_PREFIXES
        .iter()
        .find(|(prefix, _, _)| rest.starts_with(prefix.as_bytes()))?;
    let start = i + prefix.len();
    let mut end = start;
    let mut has_alnum = false;
    while end < bytes.len() && (is_key_byte(bytes[end]) || (*allow_dot && bytes[end] == b'.')) {
        if bytes[end].is_ascii_alphanumeric() {
            has_alnum = true;
        }
        end += 1;
    }
    if end - start >= *minimum && has_alnum {
        return Some((i, end, REDACTED_SECRET));
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn assert_redacts_idempotently(input: &str, expected: &str) {
        let once = redact_request_text(input);
        assert_eq!(once, expected, "input: {input}");
        let twice = redact_request_text(&once);
        assert_eq!(twice, once, "redaction must be idempotent for: {once}");
    }

    #[test]
    fn redacts_keys_headers_tokens_urls_and_pem_blocks() {
        for secret in [
            "sk-ant-api03-abcdefghijklmnop",
            "sk-proj-abcdefghijklmnop1234",
            "sk-abcdefghijklmnop1234",
            "AIzaSyDummyKeyValue1234567890",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_1234567890abcdef_123456",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-123456789012-123456789012",
            "hf_abcdefghijklmnopqrstuvwxyz",
            "gsk_abcdefghijklmnopqrstuvwxyz",
            "glpat-abcdefghijklmnopqrst",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJl",
        ] {
            assert_redacts_idempotently(&format!("key={secret}"), "key=[REDACTED_SECRET]");
        }

        assert_redacts_idempotently(
            "Authorization: Bearer short12\nAccept: application/json",
            "Authorization: [REDACTED]\nAccept: application/json",
        );
        assert_redacts_idempotently("x-api-key: my-raw-secret-value", "x-api-key: [REDACTED]");
        assert_redacts_idempotently(
            "X-Goog-Api-Key: gemini-key-value",
            "X-Goog-Api-Key: [REDACTED]",
        );
        assert_redacts_idempotently("Cookie: session=abcdef123456", "Cookie: [REDACTED]");
        assert_redacts_idempotently(
            "Use Bearer abc12345_token in header",
            "Use Bearer [REDACTED_TOKEN] in header",
        );
        assert_redacts_idempotently("Basic dXNlcjpzZWNyZXQ=", "Basic [REDACTED_TOKEN]");
        assert_redacts_idempotently(
            "https://alice:hunter2@api.example.com/v1?api_key=abc123&model=gpt-5",
            "https://[REDACTED]@api.example.com/v1?api_key=[REDACTED]&model=gpt-5",
        );

        let pem = "before\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQE\n-----END PRIVATE KEY-----\nafter";
        let scrubbed = redact_request_text(pem);
        assert!(scrubbed.contains(REDACTED_PRIVATE_KEY));
        assert!(!scrubbed.contains("MIIEvQIBADAN"));
        assert!(scrubbed.ends_with("after"));
        assert_eq!(redact_request_text(&scrubbed), scrubbed);
    }

    #[test]
    fn preserves_paths_emails_and_ordinary_prose() {
        for text in [
            "Open /Users/dev/project/src/main.rs:42 and C:\\work\\notes.md",
            "Contact team@example.com for docs",
            "These are basic concepts about bearer instruments",
            "https://example.com/search?page=2&sort=asc",
            "",
        ] {
            assert_eq!(redact_request_text(text), text);
        }
    }

    #[test]
    fn redacts_json_secret_values_while_preserving_schema_structure() {
        let mut value = json!({
            "type": "object",
            "properties": {
                "api_key": {
                    "type": "string",
                    "description": "Pass Bearer sk-proj-abcdefghijklmnop1234"
                },
                "query": {
                    "type": "string"
                }
            },
            "headers": {
                "Authorization": "Bearer secret-header-value",
                "x-api-key": "raw-header-value",
                "Accept": "application/json"
            },
            "password": "super-secret-password"
        });
        redact_request_json(&mut value);
        assert_eq!(value["properties"]["api_key"]["type"], "string");
        assert!(
            !value["properties"]["api_key"]["description"]
                .as_str()
                .unwrap_or("")
                .contains("sk-proj-abcdefghijklmnop1234")
        );
        assert_eq!(value["headers"]["Authorization"], "[REDACTED]");
        assert_eq!(value["headers"]["x-api-key"], "[REDACTED]");
        assert_eq!(value["headers"]["Accept"], "application/json");
        assert_eq!(value["password"], "[REDACTED]");
    }

    #[test]
    fn sanitize_and_bound_caps_size_rounds_messages_and_tools() {
        let huge = "x".repeat(64 * 1024);
        let mut snap = MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-5.4".into(),
            params: ModelParams {
                system_prompt: Some(format!("sys Authorization: Bearer topsecret123 {huge}")),
                ..ModelParams::default()
            },
            system_prompt: Some(format!("combined sk-ant-api03-abcdefghijklmnop {huge}")),
            native_web_search: true,
            supports_vision: true,
            image_output: Some(false),
            discovered_max_output_tokens: Some(8192),
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: (0..12)
                .map(|round_index| RequestRoundSnapshot {
                    round_index,
                    messages: (0..80)
                        .map(|m_ix| RequestMessageSnapshot {
                            role: if m_ix == 0 { Role::System } else { Role::User },
                            content: format!("msg {m_ix} {huge}"),
                            reasoning: None,
                            attachments: Vec::new(),
                            tool_calls: Vec::new(),
                            truncated: false,
                        })
                        .collect(),
                    omitted_messages: 0,
                    tools: (0..80)
                        .map(|t_ix| RequestToolSnapshot {
                            wire_name: format!("srv__tool_{t_ix}"),
                            server_id: "srv".into(),
                            name: format!("tool_{t_ix}"),
                            description: format!("desc {huge}"),
                            input_schema: json!({"type": "object", "note": huge}),
                            truncated: false,
                        })
                        .collect(),
                    omitted_tools: 0,
                    replay_state_entries: 2,
                    truncated: false,
                })
                .collect(),
            omitted_rounds: 0,
            truncated: false,
        };

        snap.sanitize_and_bound();
        assert!(snap.truncated);
        assert!(snap.omitted_rounds > 0);
        assert!(snap.rounds.len() <= MAX_REQUEST_SNAPSHOT_ROUNDS);
        assert_eq!(snap.rounds[0].round_index, 0);
        assert!(snap.serialized_byte_len() <= MAX_REQUEST_SNAPSHOT_BYTES);
        let json = snap.to_redacted_pretty_json();
        assert!(!json.contains("topsecret123"));
        assert!(!json.contains("sk-ant-api03-abcdefghijklmnop"));
        assert!(json.contains("[REDACTED"));
    }

    #[test]
    fn redacts_review_audit_gaps_idempotently() {
        // JSON-escaped headers inside text logs.
        assert_redacts_idempotently(
            r#"{\"x-api-key\": \"rawsecret\", \"Authorization\": \"Bearer abc1234\"}"#,
            r#"{\"x-api-key\": \"[REDACTED]\", \"Authorization\": \"[REDACTED]\"}"#,
        );

        // Custom / prefixed auth headers.
        for (hdr, secret) in [
            ("X-Custom-Auth", "custom-secret-val"),
            ("Private-Token", "priv-tok-123"),
            ("X-Api-Token", "apitok-456"),
            ("X-Access-Token", "accesstok-789"),
            ("X-CSRF-Token", "csrftok-abc"),
            ("Ocp-Apim-Subscription-Key", "azure-sub-key"),
            ("anthropic-api-key", "anth-raw-key"),
            ("openai-api-key", "oai-raw-key"),
            ("xi-api-key", "eleven-raw-key"),
        ] {
            assert_redacts_idempotently(&format!("{hdr}: {secret}"), &format!("{hdr}: [REDACTED]"));
        }

        // URL credentials with ws/wss/mixed-case and trailing delimiters.
        assert_redacts_idempotently(
            "connect wss://tok99@socket.example.com/ws) and Http://user@host.example.com'>",
            "connect wss://[REDACTED]@socket.example.com/ws) and Http://[REDACTED]@host.example.com'>",
        );

        // Hyphenated query parameters.
        assert_redacts_idempotently(
            "https://api.example.com/?api-key=k1&x-api-key=k2&access-token=k3&client-secret=k4&x-amz-security-token=k5&page=1",
            "https://api.example.com/?api-key=[REDACTED]&x-api-key=[REDACTED]&access-token=[REDACTED]&client-secret=[REDACTED]&x-amz-security-token=[REDACTED]&page=1",
        );

        // Short mixed-char Bearer/Basic tokens are redacted; prose stays readable.
        assert_redacts_idempotently("Bearer a1b2c3d", "Bearer [REDACTED_TOKEN]");
        assert_redacts_idempotently("Basic dXNlcg==", "Basic [REDACTED_TOKEN]");
        assert_redacts_idempotently(
            "These are basic concepts about bearer instruments",
            "These are basic concepts about bearer instruments",
        );

        // Truncated unclosed PEM block ending in a 1-15 char base64 tail.
        let truncated_pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQE\nAQAB==";
        let scrubbed = redact_request_text(truncated_pem);
        assert!(scrubbed.contains(REDACTED_PRIVATE_KEY), "{scrubbed}");
        assert!(!scrubbed.contains("AQAB=="), "{scrubbed}");
        assert_eq!(redact_request_text(&scrubbed), scrubbed);

        // CamelCase JSON keys plus headers/env maps.
        let mut payload = json!({
            "accessToken": "tok-a",
            "refreshToken": "tok-r",
            "idToken": "tok-i",
            "clientSecret": "sec-c",
            "apiSecret": "sec-a",
            "bearerToken": "tok-b",
            "authToken": "tok-auth",
            "privateKey": "priv-k",
            "sessionToken": "tok-s",
            "headers": {
                "X-Custom-Header": "custom-hdr-secret",
                "Accept": "application/json"
            },
            "env": {
                "MY_SERVICE_TOKEN": "env-svc-secret",
                "NODE_ENV": "production"
            }
        });
        redact_request_json(&mut payload);
        for key in [
            "accessToken",
            "refreshToken",
            "idToken",
            "clientSecret",
            "apiSecret",
            "bearerToken",
            "authToken",
            "privateKey",
            "sessionToken",
        ] {
            assert_eq!(payload[key], "[REDACTED]", "key: {key}");
        }
        assert_eq!(payload["headers"]["X-Custom-Header"], "[REDACTED]");
        assert_eq!(payload["headers"]["Accept"], "application/json");
        assert_eq!(payload["env"]["MY_SERVICE_TOKEN"], "[REDACTED]");
        assert_eq!(payload["env"]["NODE_ENV"], "production");
    }

    #[test]
    fn redacts_json_keys_and_env_assignments_in_text_idempotently() {
        // Bare and camelCase JSON keys in normal text.
        assert_redacts_idempotently(
            r#"{"token":"opaque-1","password":"pw1","passwd":"pw2","secret":"sec1","apiKey":"ak1","accessToken":"at1","refreshToken":"rt1","sessionToken":"st1","clientSecret":"cs1","privateKey":"pk1","page":2,"max_tokens":512}"#,
            r#"{"token":"[REDACTED]","password":"[REDACTED]","passwd":"[REDACTED]","secret":"[REDACTED]","apiKey":"[REDACTED]","accessToken":"[REDACTED]","refreshToken":"[REDACTED]","sessionToken":"[REDACTED]","clientSecret":"[REDACTED]","privateKey":"[REDACTED]","page":2,"max_tokens":512}"#,
        );

        // JSON-escaped bare and camelCase keys inside text logs.
        assert_redacts_idempotently(
            r#"{\"token\": \"opaque-esc\", \"apiKey\": \"ak-esc\", \"clientSecret\": \"cs-esc\", \"ok\": true}"#,
            r#"{\"token\": \"[REDACTED]\", \"apiKey\": \"[REDACTED]\", \"clientSecret\": \"[REDACTED]\", \"ok\": true}"#,
        );

        // Single-quoted dict and unquoted JS/YAML key with quoted value.
        assert_redacts_idempotently(
            "{'token': 'single-tok', apiKey: \"yaml-key\"}",
            "{'token': '[REDACTED]', apiKey: \"[REDACTED]\"}",
        );

        // Numeric scalar under quoted sensitive key is redacted; null/bool/object schemas stay intact.
        assert_redacts_idempotently(
            r#"{"token": 123456, "password": null, "secret": false, "properties": {"token": {"type": "string"}, "authorization": {"type": "string"}}}"#,
            r#"{"token": [REDACTED], "password": null, "secret": false, "properties": {"token": {"type": "string"}, "authorization": {"type": "string"}}}"#,
        );

        // Standalone `.env`-style assignments without `?`, `&`, or `#`.
        assert_redacts_idempotently(
            "OPENAI_API_KEY=custom_prefixless_99\nexport AWS_SECRET_ACCESS_KEY=\"raw\\\"aws\"\nMY_SERVICE_TOKEN=svc-tok\nAPP_SECRET='sec with spaces'\npassword=hunter2\nNODE_ENV=production\nENABLE_AUTH=false\nPATH=/usr/bin",
            "OPENAI_API_KEY=[REDACTED]\nexport AWS_SECRET_ACCESS_KEY=\"[REDACTED]\"\nMY_SERVICE_TOKEN=[REDACTED]\nAPP_SECRET='[REDACTED]'\npassword=[REDACTED]\nNODE_ENV=production\nENABLE_AUTH=false\nPATH=/usr/bin",
        );
        // Comparison operator `==` is not treated as assignment.
        assert_redacts_idempotently(
            "if password == expected_hash { ok }",
            "if password == expected_hash { ok }",
        );

        // Harmless prose including Title-Case `Bearer Token` and `Basic Auth` stays intact.
        assert_redacts_idempotently(
            "Configure Bearer Token or Basic Auth in settings; secret: keep it safe",
            "Configure Bearer Token or Basic Auth in settings; secret: keep it safe",
        );
        // Mixed-case non-Title-Case short tokens still get redacted.
        assert_redacts_idempotently("Bearer xYzAbC", "Bearer [REDACTED_TOKEN]");
    }

    #[test]
    fn redacts_headers_with_escaped_quotes_and_quoted_unclosed_pem_blocks() {
        // Double-quoted header containing escaped quotes and escaped trailing backslash.
        assert_redacts_idempotently(
            r#"{"Authorization": "Bearer abc\"trailing-secret", "Accept": "application/json"}"#,
            r#"{"Authorization": "[REDACTED]", "Accept": "application/json"}"#,
        );
        assert_redacts_idempotently(
            r#"{"x-api-key": "part1\\\"part2", "ok": 1}"#,
            r#"{"x-api-key": "[REDACTED]", "ok": 1}"#,
        );

        // JSON-escaped Double header containing `\\\"` and trailing `\\\\\"`.
        assert_redacts_idempotently(
            r#"{\"x-api-key\": \"first\\\"second-secret\", \"ok\": 1}"#,
            r#"{\"x-api-key\": \"[REDACTED]\", \"ok\": 1}"#,
        );
        assert_redacts_idempotently(
            r#"{\"x-api-key\": \"ends-with-slash\\\\\", \"ok\": 1}"#,
            r#"{\"x-api-key\": \"[REDACTED]\", \"ok\": 1}"#,
        );

        // Single-quoted header containing escaped quote.
        assert_redacts_idempotently(
            r#"{'x-api-key': 'one\'two-secret', 'ok': 1}"#,
            r#"{'x-api-key': '[REDACTED]', 'ok': 1}"#,
        );

        // Quoted unclosed PEM header followed by base64 continuation line after `\n`.
        let quoted_pem = "before\n-----BEGIN PRIVATE KEY----- \"note\"\nMIIEvQIBADANBgkqhkiG9w0BAQE\nAQAB==\nafter line";
        let scrubbed = redact_request_text(quoted_pem);
        assert!(scrubbed.contains(REDACTED_PRIVATE_KEY), "{scrubbed}");
        assert!(!scrubbed.contains("MIIEvQIBADAN"), "{scrubbed}");
        assert!(!scrubbed.contains("AQAB=="), "{scrubbed}");
        assert!(scrubbed.ends_with("after line"), "{scrubbed}");
        assert_eq!(redact_request_text(&scrubbed), scrubbed);

        // Single-line JSON-encoded unclosed PEM still closes cleanly at `"` when next line is prose.
        assert_redacts_idempotently(
            "{\"k\": \"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}\nnormal next line",
            "{\"k\": \"[REDACTED_PRIVATE_KEY]\"}\nnormal next line",
        );
    }

    #[test]
    fn scrub_known_secrets_respects_min_length_strips_schemes_and_runs_before_truncation() {
        let huge = "a".repeat(MAX_REQUEST_TEXT_FIELD_BYTES - 10);
        let boundary_secret = "proxy-opaque-9f8e7d6c5b4a";
        let mut snap = MessageRequestSnapshot {
            provider: ProviderKind::OpenAiCompatible,
            model: "local-model".into(),
            params: ModelParams {
                system_prompt: Some(format!("use {boundary_secret} and tiny abc")),
                ..ModelParams::default()
            },
            system_prompt: None,
            native_web_search: false,
            supports_vision: false,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: vec![RequestRoundSnapshot {
                round_index: 0,
                messages: vec![RequestMessageSnapshot {
                    role: Role::User,
                    content: format!("{huge}{boundary_secret} trailing"),
                    reasoning: Some("quoted\"secret echoed".into()),
                    attachments: Vec::new(),
                    tool_calls: vec![RequestToolCallSnapshot {
                        server_id: "srv".into(),
                        tool_name: "fetch".into(),
                        arguments: json!({"note": "tok-via-bearer", "98765432": 98_765_432}),
                        output: Some("raw err: escaped\\\"secret".into()),
                        is_error: true,
                        image_count: 0,
                        truncated: false,
                    }],
                    truncated: false,
                }],
                omitted_messages: 0,
                tools: Vec::new(),
                omitted_tools: 0,
                replay_state_entries: 0,
                truncated: false,
            }],
            omitted_rounds: 0,
            truncated: false,
        };

        snap.scrub_known_secrets([
            boundary_secret,
            "abc",
            "Bearer tok-via-bearer",
            "quoted\"secret",
            "escaped\"secret",
            "98765432",
        ]);
        snap.sanitize_and_bound();
        let json = snap.to_redacted_pretty_json();
        assert!(!json.contains(boundary_secret), "{json}");
        assert!(!json.contains("proxy-opaque"), "{json}");
        assert!(!json.contains("tok-via-bearer"), "{json}");
        assert!(!json.contains("quoted\\\"secret"), "{json}");
        assert!(!json.contains("escaped"), "{json}");
        assert!(!json.contains("98765432"), "{json}");
        assert!(
            json.contains("tiny abc"),
            "short strings must not be scrubbed: {json}"
        );
    }

    #[test]
    fn redacts_double_backslash_escape_sequences_and_scans_linearly() {
        // Even backslashes before `n`/`r`/`t` are literal backslashes + letters, NOT escape delimiters.
        for (input, expected) in [
            (
                r#"{"log": "OPENAI_API_KEY=part1\\ntrailing_secret"}"#,
                r#"{"log": "OPENAI_API_KEY=[REDACTED]"}"#,
            ),
            (
                r#"{"log": "OPENAI_API_KEY=part1\\rtrailing_secret"}"#,
                r#"{"log": "OPENAI_API_KEY=[REDACTED]"}"#,
            ),
            (
                r#"{"log": "OPENAI_API_KEY=part1\\ttrailing_secret"}"#,
                r#"{"log": "OPENAI_API_KEY=[REDACTED]"}"#,
            ),
            (
                r#"{"log": "x-api-key: part1\\ntrailing_secret"}"#,
                r#"{"log": "x-api-key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "x-api-key: part1\\rtrailing_secret"}"#,
                r#"{"log": "x-api-key: [REDACTED]"}"#,
            ),
            // Odd backslashes (`\\\n` = literal `\` + escaped `\n`) stop before `\n` and keep valid JSON.
            (
                r#"{"log": "OPENAI_API_KEY=part1\\\nnext_line"}"#,
                r#"{"log": "OPENAI_API_KEY=[REDACTED]\nnext_line"}"#,
            ),
            (
                r#"{"log": "x-api-key: part1\\\nnext_line"}"#,
                r#"{"log": "x-api-key: [REDACTED]\nnext_line"}"#,
            ),
        ] {
            assert_redacts_idempotently(input, expected);
            let parsed: Result<Value, _> = serde_json::from_str(expected);
            assert!(
                parsed.is_ok(),
                "redacted output must remain valid JSON: {expected}"
            );
        }

        // Long backslash runs must execute in strictly linear O(N) time (no O(N^2) rescan).
        let started = std::time::Instant::now();
        let long_env = format!("OPENAI_API_KEY={}", "\\".repeat(100_000));
        assert_eq!(redact_request_text(&long_env), "OPENAI_API_KEY=[REDACTED]");
        let long_hdr = format!("Authorization: {}", "\\".repeat(100_000));
        assert_eq!(redact_request_text(&long_hdr), "Authorization: [REDACTED]");
        let long_unclosed_arrays = "\"token\": [".repeat(10_000);
        let _ = redact_request_text(&long_unclosed_arrays);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "backslash / array redaction took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn redacts_json_array_values_under_sensitive_headers_and_keys_preserving_valid_json() {
        let multi_hdr = r#"{"X-Api-Key": ["raw-key-123"], "Set-Cookie": ["session=abc123"], "Accept": ["application/json"]}"#;
        let expected_hdr = r#"{"X-Api-Key": "[REDACTED]", "Set-Cookie": "[REDACTED]", "Accept": ["application/json"]}"#;
        assert_redacts_idempotently(multi_hdr, expected_hdr);
        let parsed_text: Value = serde_json::from_str(expected_hdr).expect("valid redacted JSON");
        let mut parsed_json: Value = serde_json::from_str(multi_hdr).expect("valid input JSON");
        redact_request_json(&mut parsed_json);
        assert_eq!(parsed_text, parsed_json);

        let token_arr = r#"{"token": ["opaque-tok-1", "opaque-tok-2"], "page": [1, 2]}"#;
        let expected_tok = r#"{"token": "[REDACTED]", "page": [1, 2]}"#;
        assert_redacts_idempotently(token_arr, expected_tok);
        let parsed_tok_text: Value =
            serde_json::from_str(expected_tok).expect("valid redacted JSON");
        let mut parsed_tok_json: Value = serde_json::from_str(token_arr).expect("valid input JSON");
        redact_request_json(&mut parsed_tok_json);
        assert_eq!(parsed_tok_text, parsed_tok_json);

        // Escaped quotes & brackets inside array strings, nested/multiline arrays, JSON-escaped,
        // single-quoted, unquoted HTTP header arrays, empty arrays, and preserved JSON Schema objects.
        assert_redacts_idempotently(
            r#"{"X-Api-Key": ["part1\"still]secret", "k2"], "Accept": ["text/plain"]}"#,
            r#"{"X-Api-Key": "[REDACTED]", "Accept": ["text/plain"]}"#,
        );
        assert_redacts_idempotently(
            "{\n  \"X-Api-Key\": [\n    \"raw-key-1\",\n    \"raw-key-2\"\n  ]\n}",
            "{\n  \"X-Api-Key\": \"[REDACTED]\"\n}",
        );
        assert_redacts_idempotently(
            r#"{\"X-Api-Key\": [\"raw-key-123\", \"k\\\"2\"], \"token\": [\"opaque-tok-1\"]}"#,
            r#"{\"X-Api-Key\": \"[REDACTED]\", \"token\": \"[REDACTED]\"}"#,
        );
        assert_redacts_idempotently(
            "{'token': ['opaque-tok-1', 'opaque-tok-2'], 'ok': true}",
            "{'token': '[REDACTED]', 'ok': true}",
        );
        assert_redacts_idempotently(r#"X-Api-Key: ["raw-key-123"]"#, "X-Api-Key: [REDACTED]");
        assert_redacts_idempotently(
            r#"{"log": "X-Api-Key: [\"raw-key-123\"]"}"#,
            r#"{"log": "X-Api-Key: [REDACTED]"}"#,
        );
        assert_redacts_idempotently(
            r#"{"token": [], "properties": {"token": {"type": "string"}, "X-Api-Key": {"type": "string"}}}"#,
            r#"{"token": [], "properties": {"token": {"type": "string"}, "X-Api-Key": {"type": "string"}}}"#,
        );
    }

    #[test]
    fn redacts_quoted_unclosed_pem_with_escaped_quotes_and_even_backslash_key_prefixes() {
        // Quoted unclosed PEM inside a JSON string with escaped `\"note\"` before `\n`.
        let pem_with_escaped_quote = "{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}\nnormal next line";
        let expected = "{\"body\": \"[REDACTED_PRIVATE_KEY]\"}\nnormal next line";
        assert_redacts_idempotently(pem_with_escaped_quote, expected);
        let first_line = expected.lines().next().unwrap_or("");
        assert!(
            serde_json::from_str::<Value>(first_line).is_ok(),
            "first line must stay valid JSON: {first_line}"
        );

        // Single-line JSON without trailing newline preserves subsequent fields and valid JSON.
        let single_line_pem = "{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\", \"ok\": true}";
        let expected_single = "{\"body\": \"[REDACTED_PRIVATE_KEY]\", \"ok\": true}";
        assert_redacts_idempotently(single_line_pem, expected_single);
        assert!(serde_json::from_str::<Value>(expected_single).is_ok());

        // JSON-escaped single-line unclosed PEM preserves its escaped `\"` closing delimiter.
        let json_escaped_pem =
            r#"{\"body\": \"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}"#
                .to_owned()
                + "\nnormal next line";
        let expected_escaped =
            r#"{\"body\": \"[REDACTED_PRIVATE_KEY]\"}"#.to_owned() + "\nnormal next line";
        assert_redacts_idempotently(&json_escaped_pem, &expected_escaped);

        // JSON-escaped single-line unclosed PEM with inner `\\\"note\\\"` and trailing `\\\\\"`.
        let json_escaped_with_note =
            r#"{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADAN\\\\\"}"#
                .to_owned()
                + "\nnormal";
        let expected_escaped_note =
            r#"{\"body\": \"[REDACTED_PRIVATE_KEY]\"}"#.to_owned() + "\nnormal";
        assert_redacts_idempotently(&json_escaped_with_note, &expected_escaped_note);

        // Prefixed quoted unclosed PEM inside a JSON string.
        assert_redacts_idempotently(
            "{\"body\": \"prefix -----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADAN\"}\nnormal",
            "{\"body\": \"prefix [REDACTED_PRIVATE_KEY]\"}\nnormal",
        );

        // Even-backslash prefix before `"token"` must classify as `Double`, not `EscapedDouble`.
        assert_redacts_idempotently(
            r#"\\"token": "even-backslash-secret""#,
            r#"\\"token": "[REDACTED]""#,
        );
        assert_redacts_idempotently(
            r#"\\"X-Api-Key": ["even-bs-array-secret"]"#,
            r#"\\"X-Api-Key": "[REDACTED]""#,
        );
    }

    #[test]
    fn scrubs_attachment_mime_type_for_both_known_and_pattern_secrets() {
        let opaque = "opaque_mime_secret_778899";
        let mut snap = MessageRequestSnapshot {
            provider: ProviderKind::OpenAi,
            model: "gpt-5.4".into(),
            params: ModelParams::default(),
            system_prompt: None,
            native_web_search: false,
            supports_vision: false,
            image_output: None,
            discovered_max_output_tokens: None,
            num_ctx: None,
            tools_rejected: false,
            captured_at: Utc::now(),
            rounds: vec![RequestRoundSnapshot {
                round_index: 0,
                messages: vec![RequestMessageSnapshot {
                    role: Role::User,
                    content: "hi".into(),
                    reasoning: None,
                    attachments: vec![RequestAttachmentSnapshot {
                        name: format!("doc-{opaque}.txt"),
                        mime_type: format!("text/plain; token={opaque}; auth=Bearer tok98765_xyz"),
                        kind: AttachmentKind::File,
                        size_bytes: 12,
                        data_included: false,
                    }],
                    tool_calls: Vec::new(),
                    truncated: false,
                }],
                omitted_messages: 0,
                tools: Vec::new(),
                omitted_tools: 0,
                replay_state_entries: 0,
                truncated: false,
            }],
            omitted_rounds: 0,
            truncated: false,
        };

        snap.scrub_known_secrets([opaque]);
        snap.sanitize_and_bound();
        let att = &snap.rounds[0].messages[0].attachments[0];
        assert!(!att.name.contains(opaque), "{}", att.name);
        assert!(!att.mime_type.contains(opaque), "{}", att.mime_type);
        assert!(!att.mime_type.contains("tok98765_xyz"), "{}", att.mime_type);
        assert!(att.mime_type.contains("[REDACTED"), "{}", att.mime_type);
    }

    #[test]
    fn redacts_unquoted_header_json_arrays_with_trailing_text_truncation_and_nesting() {
        // Balanced JSON array followed by trailing non-delimiter text keeps trailing text intact.
        assert_redacts_idempotently(
            r#"X-Api-Key: ["raw-key-123"] status=401"#,
            "X-Api-Key: [REDACTED] status=401",
        );
        let escaped_trailing = r#"{"log": "X-Api-Key: [\"raw-key-123\"] status=401"}"#;
        let expected_escaped_trailing = r#"{"log": "X-Api-Key: [REDACTED] status=401"}"#;
        assert_redacts_idempotently(escaped_trailing, expected_escaped_trailing);
        assert!(serde_json::from_str::<Value>(expected_escaped_trailing).is_ok());

        assert_redacts_idempotently(
            r#"X-Api-Key: [["nested-1", "nested-2"]] status=401"#,
            "X-Api-Key: [REDACTED] status=401",
        );

        // Truncated/unclosed JSON arrays under unquoted headers fail closed without leaking.
        assert_redacts_idempotently(
            r#"X-Api-Key: ["raw-key-123", "raw-key-456"#,
            "X-Api-Key: [REDACTED]",
        );
        assert_redacts_idempotently(
            "X-Api-Key: [\"raw-key-123\", \"raw-key-456\nAccept: application/json",
            "X-Api-Key: [REDACTED]\nAccept: application/json",
        );

        let truncated_escaped = r#"{"log": "X-Api-Key: [\"raw-key-123"}"#;
        let expected_truncated_escaped = r#"{"log": "X-Api-Key: [REDACTED]"}"#;
        assert_redacts_idempotently(truncated_escaped, expected_truncated_escaped);
        assert!(serde_json::from_str::<Value>(expected_truncated_escaped).is_ok());

        let truncated_escaped_multi = r#"{"log": "X-Api-Key: [\"raw-key-123\", \"raw-key-456"}"#;
        assert_redacts_idempotently(truncated_escaped_multi, expected_truncated_escaped);

        let truncated_numeric = r#"{"log": "X-Api-Key: [1, 2"}"#;
        assert_redacts_idempotently(truncated_numeric, expected_truncated_escaped);

        // Nested JSON-escaped arrays, object arrays, and mixed primitive/string arrays.
        let nested_escaped = r#"{"log": "X-Api-Key: [[\"nested-secret\"]]"} "#;
        let expected_nested_escaped = r#"{"log": "X-Api-Key: [REDACTED]"} "#;
        assert_redacts_idempotently(nested_escaped, expected_nested_escaped);
        assert!(serde_json::from_str::<Value>(expected_nested_escaped.trim()).is_ok());

        let object_arr_escaped = r#"{"log": "X-Api-Key: [{\"key\": \"nested-secret\"}]"}"#;
        assert_redacts_idempotently(object_arr_escaped, expected_truncated_escaped);

        let mixed_arr_escaped = r#"{"log": "X-Api-Key: [1, \"raw-key-123\"]"}"#;
        assert_redacts_idempotently(mixed_arr_escaped, expected_truncated_escaped);

        // Non-structured bracket prefix followed by header secret still redacts the full value.
        assert_redacts_idempotently(
            "Authorization: [tag] real-secret",
            "Authorization: [REDACTED]",
        );
        let json_tag = r#"{"log": "Authorization: [tag] real-secret"}"#;
        let expected_json_tag = r#"{"log": "Authorization: [REDACTED]"}"#;
        assert_redacts_idempotently(json_tag, expected_json_tag);
        assert!(serde_json::from_str::<Value>(expected_json_tag).is_ok());

        // Repeated unclosed unquoted header arrays must execute in linear O(N) time.
        let started = std::time::Instant::now();
        let repeated = "X-Api-Key: [".repeat(10_000);
        assert_eq!(redact_request_text(&repeated), "X-Api-Key: [REDACTED]");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "unquoted header array scan took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn redacts_unclosed_pem_when_escaped_quotes_precede_header_and_on_eof_tails() {
        // Escaped `\"` inside an outer double-quoted JSON string before PEM must not switch
        // LineQuoteTracker into EscapedDouble mode and stop early at `\"note\"`.
        let multi_line = "{\"body\": \"say \\\" -----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}\nnormal next line";
        let expected_multi = "{\"body\": \"say \\\" [REDACTED_PRIVATE_KEY]\"}\nnormal next line";
        assert_redacts_idempotently(multi_line, expected_multi);
        assert!(serde_json::from_str::<Value>(expected_multi.lines().next().unwrap_or("")).is_ok());

        // Same payload on a single line without trailing newline preserves subsequent JSON fields.
        let single_line = "{\"body\": \"say \\\" -----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\", \"ok\": true}";
        let expected_single = "{\"body\": \"say \\\" [REDACTED_PRIVATE_KEY]\", \"ok\": true}";
        assert_redacts_idempotently(single_line, expected_single);
        assert!(serde_json::from_str::<Value>(expected_single).is_ok());

        // Realistic JSON error payload with `\": ` before PEM.
        let json_error = "{\"error\": \"parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}\nnormal";
        let expected_json_error =
            "{\"error\": \"parse failed near \\\": [REDACTED_PRIVATE_KEY]\"}\nnormal";
        assert_redacts_idempotently(json_error, expected_json_error);
        assert!(
            serde_json::from_str::<Value>(expected_json_error.lines().next().unwrap_or("")).is_ok()
        );

        // Standalone non-JSON line with `\": ` before PEM (both escaped `\n` and real newline).
        assert_redacts_idempotently(
            r#"parse failed near \": -----BEGIN PRIVATE KEY----- \"note\"\nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
            r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
        );
        let standalone_real_nl = "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\"\nMIIEvQIBADANBgkqhkiG9w0BAQE";
        let scrubbed_standalone = redact_request_text(standalone_real_nl);
        assert!(
            scrubbed_standalone.contains(REDACTED_PRIVATE_KEY),
            "{scrubbed_standalone}"
        );
        assert!(
            !scrubbed_standalone.contains("MIIEvQIBADANBgkqhkiG9w0BAQE"),
            "{scrubbed_standalone}"
        );
        assert_eq!(
            redact_request_text(&scrubbed_standalone),
            scrubbed_standalone
        );

        // `\"` immediately preceding `-----BEGIN` inside an outer JSON string must still scan
        // to the outer unescaped `"` rather than closing early at `\"note\"`.
        let adjacent_escaped = "{\"body\": \"raw key: \\\"-----BEGIN PRIVATE KEY----- \\\"note\\\"\\nMIIEvQIBADANBgkqhkiG9w0BAQE\\\"\"}\nnormal";
        let expected_adjacent = "{\"body\": \"raw key: \\\"[REDACTED_PRIVATE_KEY]\"}\nnormal";
        assert_redacts_idempotently(adjacent_escaped, expected_adjacent);
        assert!(
            serde_json::from_str::<Value>(expected_adjacent.lines().next().unwrap_or("")).is_ok()
        );

        // Comma after inner `\"note\"` inside an outer JSON string must not close early either.
        let inner_comma = "{\"body\": \"say \\\" -----BEGIN PRIVATE KEY----- \\\"note\\\", \\nMIIEvQIBADANBgkqhkiG9w0BAQE\"}";
        let expected_inner_comma = "{\"body\": \"say \\\" [REDACTED_PRIVATE_KEY]\"}";
        assert_redacts_idempotently(inner_comma, expected_inner_comma);
        assert!(serde_json::from_str::<Value>(expected_inner_comma).is_ok());

        // Quoted PEM line followed by a short all-lowercase final-line base64 tail at EOF.
        let eof_tail = "\"-----BEGIN PRIVATE KEY----- \"note\"\nabcdefgh";
        let scrubbed_eof = redact_request_text(eof_tail);
        assert!(
            scrubbed_eof.contains(REDACTED_PRIVATE_KEY),
            "{scrubbed_eof}"
        );
        assert!(!scrubbed_eof.contains("abcdefgh"), "{scrubbed_eof}");
        assert!(!scrubbed_eof.contains("note"), "{scrubbed_eof}");
        assert_eq!(redact_request_text(&scrubbed_eof), scrubbed_eof);
    }

    #[test]
    fn redacts_escaped_whitespace_and_escaped_quotes_in_unquoted_header_arrays() {
        let valid_json_cases = [
            // Escaped whitespace (`\n`, `\r`, `\t`) inside pretty-printed JSON-escaped header arrays.
            (
                r#"{"log": "X-Api-Key: [\n  \"raw-key-123\"\n]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\t\"raw-key-123\"]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\r\n\t\"raw-key-123\"\r\n]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\n  \"raw-key-123"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1,\n  \"raw-key-123\"]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [{\n  \"key\": \"raw-key-123\"\n}]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [[\n  \"nested-secret\"\n]]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\n  \"raw-key-123\"\n]\nAccept: text/plain"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]\nAccept: text/plain"}"#,
            ),
            // Multi-backslash parity before `n` (`\\\n` = literal `\` + escaped newline; `\\n` = literal `\n`).
            (
                r#"{"log": "X-Api-Key: [\\\n  \"raw-key-123\"]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\"part1\\npart2\", \"raw-key-123\"]"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\n\"status=401"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            // Truncated structured arrays followed by odd/even backslash runs before `"`.
            (
                r#"{"log": "X-Api-Key: [1, 2\"status=401"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\\"status=401"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            // Truncated arrays ending right after `,` / `{` / `\n` before the outer closing `"`.
            (
                r#"{"log": "X-Api-Key: [1,\n"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [{\n"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, ", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            // Empty arrays with escaped whitespace stay intact and valid JSON.
            (
                r#"{"log": "X-Api-Key: [\n]"}"#,
                r#"{"log": "X-Api-Key: [\n]"}"#,
            ),
        ];

        for (input, expected) in valid_json_cases {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "test input must be valid JSON: {input}"
            );
            assert_redacts_idempotently(input, expected);
            assert!(
                serde_json::from_str::<Value>(expected).is_ok(),
                "redacted output must remain valid JSON: {expected}"
            );
            assert!(
                !expected.contains("raw-key-123") && !expected.contains("nested-secret"),
                "secret leaked in output: {expected}"
            );
        }

        // Empty JSON-escaped array under an escaped sensitive key stays intact.
        assert_redacts_idempotently(r#"{\"token\": [\n]}"#, r#"{\"token\": [\n]}"#);
        assert_redacts_idempotently(
            r#"{\"token\": [\n  \"opaque-tok-1\"\n]}"#,
            r#"{\"token\": \"[REDACTED]\"}"#,
        );
    }

    #[test]
    fn redacts_escaped_double_pem_with_non_delimited_inner_quotes_and_preserves_valid_json_escaped_pem()
     {
        // All five standalone/non-delimited `\"` PEM reproducers (literal `\n` and real newline).
        let literal_nl_repros = [
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \"note\", \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \"note\"}\nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \"note\"]\nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"raw: \"-----BEGIN PRIVATE KEY----- \"note\", \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"raw: \"[REDACTED_PRIVATE_KEY]"#,
            ),
        ];
        for (input, expected) in literal_nl_repros {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains("MIIEvQIBADAN"), "{expected}");
            assert!(!expected.contains("note"), "{expected}");
        }

        let real_nl_repros = [
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\", \nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\"}\nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\"]\nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "raw: \\\"-----BEGIN PRIVATE KEY----- \\\"note\\\", \nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\"note\\\", \nabcdefgh",
        ];
        for input in real_nl_repros {
            let scrubbed = redact_request_text(input);
            assert!(
                scrubbed.contains(REDACTED_PRIVATE_KEY),
                "missing placeholder for {input:?} -> {scrubbed:?}"
            );
            assert!(
                !scrubbed.contains("MIIEvQIBADAN") && !scrubbed.contains("abcdefgh"),
                "key body leaked for {input:?} -> {scrubbed:?}"
            );
            assert!(
                !scrubbed.contains("note"),
                "quoted note caused early close for {input:?} -> {scrubbed:?}"
            );
            assert_eq!(
                redact_request_text(&scrubbed),
                scrubbed,
                "not idempotent: {scrubbed:?}"
            );
        }

        // Genuine JSON-escaped PEM strings with inner `\\\"` (`bs % 4 == 3`) and valid closing `\"`
        // still close cleanly without eating the enclosing JSON.
        for (input, expected) in [
            (
                r#"{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\", \\nMIIEvQIBADANBgkqhkiG9w0BAQE\", \"ok\": true}"#,
                r#"{\"body\": \"[REDACTED_PRIVATE_KEY]\", \"ok\": true}"#,
            ),
            (
                r#"{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\"}\\nMIIEvQIBADAN\\\\\", \"ok\": true}"#,
                r#"{\"body\": \"[REDACTED_PRIVATE_KEY]\", \"ok\": true}"#,
            ),
            (
                r#"{\"arr\": [\"-----BEGIN PRIVATE KEY----- \\\"note\\\"]\\nMIIEvQIBADAN\"], \"ok\": true}"#,
                r#"{\"arr\": [\"[REDACTED_PRIVATE_KEY]\"], \"ok\": true}"#,
            ),
        ] {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains("MIIEvQIBADAN"), "{expected}");
        }
    }

    #[test]
    fn matrix_preserves_json_validity_idempotency_and_redacts_secrets_across_quoting_and_escapes() {
        let secret = "opaque_matrix_secret_987654";

        // Matrix 1: Escaped whitespace × array shapes inside valid outer JSON strings.
        for ws in ["\\n", "\\r\\n", "\\t", "\\n  ", "\\r\\n\\t", "\\\\\\n"] {
            let payloads = [
                format!(r#"{{"log": "X-Api-Key: [{ws}\"{secret}\"{ws}]"}}"#),
                format!(r#"{{"log": "X-Api-Key: [1,{ws}\"{secret}\"]"}}"#),
                format!(r#"{{"log": "X-Api-Key: [{{{ws}\"key\": \"{secret}\"{ws}}}]"}}"#),
                format!(r#"{{"log": "X-Api-Key: [[{ws}\"{secret}\"{ws}]]"}}"#),
                format!(r#"{{"log": "X-Api-Key: [{ws}\"{secret}"}}"#),
                format!(r#"{{"log": "X-Api-Key: [{ws}\"{secret}\"{ws}]", "ok": true}}"#),
            ];
            for payload in payloads {
                assert!(
                    serde_json::from_str::<Value>(&payload).is_ok(),
                    "matrix input invalid JSON: {payload}"
                );
                let once = redact_request_text(&payload);
                assert!(
                    serde_json::from_str::<Value>(&once).is_ok(),
                    "redacted matrix output invalid JSON: {payload} -> {once}"
                );
                assert!(
                    !once.contains(secret),
                    "secret leaked in matrix output: {payload} -> {once}"
                );
                assert!(once.contains(REDACTED), "missing placeholder: {once}");
                assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
            }
        }

        // Matrix 2: Truncated non-string arrays with backslash/quote suffixes inside valid JSON.
        for suffix in [
            r#"\"status=401"#,
            r#"\\\"status=401"#,
            r#"\\"#,
            r#"\\\\"#,
            r#"\\n\"status=401"#,
            r#"\\r\"status=401"#,
            r#"\\t\"status=401"#,
            r#""#,
        ] {
            let payload = format!(r#"{{"log": "X-Api-Key: [1, 2{suffix}", "ok": true}}"#);
            assert!(
                serde_json::from_str::<Value>(&payload).is_ok(),
                "suffix input invalid JSON: {payload}"
            );
            let once = redact_request_text(&payload);
            assert!(
                serde_json::from_str::<Value>(&once).is_ok(),
                "redacted suffix output invalid JSON: {payload} -> {once}"
            );
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
        }

        // Matrix 3: PEM quoting variants inside valid JSON objects (single-line and multi-line).
        let pem_key_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj";
        for delim in [", ", "}", "]", ""] {
            let inner = format!("-----BEGIN PRIVATE KEY----- \"note\"{delim}\n{pem_key_body}");
            let obj = json!({ "body": inner, "ok": true });
            let serialized = serde_json::to_string(&obj).expect("serialize JSON");
            let once = redact_request_text(&serialized);
            assert!(
                serde_json::from_str::<Value>(&once).is_ok(),
                "redacted PEM JSON invalid: {once}"
            );
            assert!(
                !once.contains(pem_key_body),
                "PEM body leaked in JSON: {once}"
            );
            assert!(once.contains(REDACTED_PRIVATE_KEY), "{once}");
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");

            // Nested JSON-escaped string (`serde_json` of a serialized JSON object).
            let double_serialized = serde_json::to_string(&json!({ "raw": serialized, "ok": 1 }))
                .expect("serialize nested JSON");
            let once_nested = redact_request_text(&double_serialized);
            assert!(
                serde_json::from_str::<Value>(&once_nested).is_ok(),
                "redacted nested PEM JSON invalid: {once_nested}"
            );
            assert!(
                !once_nested.contains(pem_key_body),
                "PEM body leaked in nested JSON: {once_nested}"
            );
            assert_eq!(
                redact_request_text(&once_nested),
                once_nested,
                "not idempotent: {once_nested}"
            );
        }
    }

    #[test]
    fn redacts_thousands_of_unclosed_quoted_pem_markers_in_linear_time() {
        let count = 5_000usize;
        let mut single_line = String::with_capacity(count * 42);
        single_line.push('{');
        for i in 0..count {
            if i > 0 {
                single_line.push(',');
            }
            single_line.push_str(&format!("\"k{i}\":\"-----BEGIN PRIVATE KEY-----\""));
        }
        single_line.push('}');

        let started = std::time::Instant::now();
        let scrubbed_single = redact_request_text(&single_line);
        let single_elapsed = started.elapsed();
        assert!(
            single_elapsed < std::time::Duration::from_secs(2),
            "single-line unclosed PEM scan took too long (expected O(N)): {single_elapsed:?}"
        );
        let parsed: Value =
            serde_json::from_str(&scrubbed_single).expect("single-line PEM JSON must stay valid");
        assert_eq!(parsed["k0"], REDACTED_PRIVATE_KEY);
        assert_eq!(parsed[format!("k{}", count - 1)], REDACTED_PRIVATE_KEY);
        assert_eq!(redact_request_text(&scrubbed_single), scrubbed_single);

        // Same 5,000 unclosed PEM markers on line 1 followed by a huge non-PEM line 2 and a
        // non-private-key `-----END CERTIFICATE-----` marker at EOF.
        let second_line = format!(
            "normal trailing line {} -----END CERTIFICATE-----",
            "x".repeat(100_000)
        );
        let multi_line = format!("{single_line}\n{second_line}");
        let started_multi = std::time::Instant::now();
        let scrubbed_multi = redact_request_text(&multi_line);
        let multi_elapsed = started_multi.elapsed();
        assert!(
            multi_elapsed < std::time::Duration::from_secs(2),
            "multi-line unclosed PEM scan took too long (expected O(N)): {multi_elapsed:?}"
        );
        let mut lines = scrubbed_multi.splitn(2, '\n');
        let first = lines.next().unwrap_or("");
        let second = lines.next().unwrap_or("");
        assert!(
            serde_json::from_str::<Value>(first).is_ok(),
            "first line must stay valid JSON"
        );
        assert_eq!(second, second_line);
        assert_eq!(redact_request_text(&scrubbed_multi), scrubbed_multi);
    }

    #[test]
    fn redacts_raw_unquoted_header_arrays_with_structural_punctuation_without_leaking() {
        let secret = "real_secret_token_12345";
        let raw_cases = [
            r#"X-Api-Key: ["]]", "real_secret_token_12345"]"#,
            r#"X-Api-Key: ["}}", "real_secret_token_12345"]"#,
            r#"X-Api-Key: ["}]", "real_secret_token_12345"]"#,
            r#"X-Api-Key: ["],", "real_secret_token_12345"]"#,
            r#"X-Api-Key: ["},", "real_secret_token_12345"]"#,
            r#"X-Api-Key: ["} ,", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "}}real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "],real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "},real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "}}secret", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "],secret", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [",", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [":", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, "],12345", "real_secret_token_12345"]"#,
            r#"X-Api-Key: [1, 2"real_secret_token_12345"]"#,
        ];

        for input in raw_cases {
            assert_redacts_idempotently(input, "X-Api-Key: [REDACTED]");
            let balanced_prefix = format!(r#"msg="ok" {input}"#);
            assert_redacts_idempotently(&balanced_prefix, r#"msg="ok" X-Api-Key: [REDACTED]"#);
        }

        // Even when a stray unmatched `"` appeared earlier on the same line, tightened
        // `is_outer_json_closing_quote` must still reject non-structural tails after `}`/`]`.
        let stray_quote_cases = [
            r#"err " X-Api-Key: ["]]", "real_secret_token_12345"]"#,
            r#"err " X-Api-Key: ["}}", "real_secret_token_12345"]"#,
            r#"err " X-Api-Key: ["}]", "real_secret_token_12345"]"#,
            r#"err " X-Api-Key: [1, "}}real_secret_token_12345"]"#,
            r#"err " X-Api-Key: [1, "],real_secret_token_12345"]"#,
            r#"err " X-Api-Key: [1, "},real_secret_token_12345"]"#,
            r#"err " X-Api-Key: [1, "],12345", "real_secret_token_12345"]"#,
            r#"err " X-Api-Key: ["real_secret_token_12345"]"#,
        ];

        for input in stray_quote_cases {
            let scrubbed = redact_request_text(input);
            assert_eq!(scrubbed, r#"err " X-Api-Key: [REDACTED]"#, "input: {input}");
            assert!(!scrubbed.contains(secret), "{scrubbed}");
            assert_eq!(redact_request_text(&scrubbed), scrubbed);
        }
    }

    #[test]
    fn preserves_valid_json_for_truncated_header_arrays_across_pretty_objects_arrays_and_keys() {
        let exact_cases = [
            (
                "{\n  \"log\": \"X-Api-Key: [1, \",\n  \"ok\": true\n}",
                "{\n  \"log\": \"X-Api-Key: [REDACTED]\",\n  \"ok\": true\n}",
            ),
            (
                "{\n  \"log\": \"X-Api-Key: [1,\\n\",\n  \"ok\": true\n}",
                "{\n  \"log\": \"X-Api-Key: [REDACTED]\",\n  \"ok\": true\n}",
            ),
            (
                "{\n  \"log\": \"X-Api-Key: [\",\n  \"ok\": true\n}",
                "{\n  \"log\": \"X-Api-Key: [REDACTED]\",\n  \"ok\": true\n}",
            ),
            (
                r#"{"logs": ["X-Api-Key: [1, ", "ok"]}"#,
                r#"{"logs": ["X-Api-Key: [REDACTED]", "ok"]}"#,
            ),
            (
                r#"["X-Api-Key: [1, ", "second"]"#,
                r#"["X-Api-Key: [REDACTED]", "second"]"#,
            ),
            (
                r#"["X-Api-Key: [1, ", 123]"#,
                r#"["X-Api-Key: [REDACTED]", 123]"#,
            ),
            (
                r#"{"X-Api-Key: [1, ": "ok"}"#,
                r#"{"X-Api-Key: [REDACTED]": "ok"}"#,
            ),
            (
                r#"{"a": [{"log": "X-Api-Key: [1, "}], "b": true}"#,
                r#"{"a": [{"log": "X-Api-Key: [REDACTED]"}], "b": true}"#,
            ),
        ];

        for (input, expected) in exact_cases {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "input must be valid JSON: {input}"
            );
            assert_redacts_idempotently(input, expected);
            assert!(
                serde_json::from_str::<Value>(expected).is_ok(),
                "output must remain valid JSON: {expected}"
            );
        }

        // NDJSON line with nested closing delimiters followed by a plain-text line.
        let ndjson = "{\"a\": [{\"log\": \"X-Api-Key: [1, \"}]}\nnormal next line";
        let expected_ndjson = "{\"a\": [{\"log\": \"X-Api-Key: [REDACTED]\"}]}\nnormal next line";
        assert_redacts_idempotently(ndjson, expected_ndjson);
        assert!(
            serde_json::from_str::<Value>(expected_ndjson.lines().next().unwrap_or("")).is_ok()
        );

        // Matrix across compact + pretty JSON objects, arrays (every JSON sibling type),
        // object keys, nested containers, and sibling keys > 256 bytes.
        let long_key = "k".repeat(400);
        let headers = [
            "X-Api-Key: [",
            "X-Api-Key: [1, ",
            "X-Api-Key: [1,\n",
            "X-Api-Key: [{",
            "X-Api-Key: [1, 2",
        ];

        for header in headers {
            let mut key_obj = serde_json::Map::new();
            key_obj.insert(header.to_owned(), json!("ok"));
            let mut long_sibling_obj = serde_json::Map::new();
            long_sibling_obj.insert("log".to_owned(), json!(header));
            long_sibling_obj.insert(long_key.clone(), json!(true));

            let values = vec![
                json!({ "log": header, "ok": true }),
                json!({ "ok": true, "log": header }),
                Value::Object(long_sibling_obj),
                json!({ "logs": [header, "ok"] }),
                json!([header, "second"]),
                json!([header, 123]),
                json!([header, -0.5e2]),
                json!([header, true]),
                json!([header, false]),
                json!([header, null]),
                json!([header, { "nested": 1 }]),
                json!([header, [1, 2]]),
                json!([header]),
                json!({ "a": [{ "log": header }], "b": true }),
                json!({ "a": [{ "log": header }] }),
                Value::Object(key_obj),
            ];

            for val in values {
                for serialized in [
                    serde_json::to_string(&val).expect("compact json"),
                    serde_json::to_string_pretty(&val).expect("pretty json"),
                ] {
                    let once = redact_request_text(&serialized);
                    assert!(
                        serde_json::from_str::<Value>(&once).is_ok(),
                        "redacted JSON invalid for {serialized:?} -> {once:?}"
                    );
                    assert!(
                        once.contains(REDACTED),
                        "missing [REDACTED] for {serialized:?} -> {once:?}"
                    );
                    assert_eq!(
                        redact_request_text(&once),
                        once,
                        "not idempotent for {once:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn redacts_double_serialized_json_header_arrays_without_leaking_or_corrupting_json() {
        let secret = "secret_val_12345";

        // Exact Round 4 Finding 2 reproducers.
        let exact_repros = [
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, \\\"secret_val_12345\\\"]\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [{\\\"key\\\": \\\"secret_val_12345\\\"}]\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [[\\\"secret_val_12345\\\"]]\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1,\\n  \\\"secret_val_12345\\\"\\n]\", \"ok\": true}", "ok": 1}"#,
        ];

        for input in exact_repros {
            let once = redact_request_text(input);
            assert!(!once.contains(secret), "secret leaked: {input} -> {once}");
            assert!(once.contains(REDACTED), "missing placeholder: {once}");
            let outer: Value =
                serde_json::from_str(&once).expect("outer JSON must stay valid after redaction");
            assert_eq!(outer["ok"], 1);
            let inner_raw = outer["raw"].as_str().expect("raw field must remain string");
            let inner: Value = serde_json::from_str(inner_raw)
                .expect("inner JSON inside raw must stay valid after redaction");
            assert_eq!(inner["ok"], true);
            assert_eq!(inner["log"], "X-Api-Key: [REDACTED]");
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
        }

        // Single-serialized malformed suffix enters double-escaped string tracking and terminates
        // cleanly at the outer closing quote with zero leak and valid outer JSON.
        let raw_suffix = r#"{"log": "X-Api-Key: [1, 2\\\"status=401"}"#;
        let expected_raw_suffix = r#"{"log": "X-Api-Key: [REDACTED]"}"#;
        assert_redacts_idempotently(raw_suffix, expected_raw_suffix);
        assert!(serde_json::from_str::<Value>(expected_raw_suffix).is_ok());

        // Double-serialization matrix across compact and pretty-printed layers, primitives,
        // nested objects/arrays, escaped quotes/backslashes, trailing text, and truncations.
        let inner_headers = [
            format!(r#"X-Api-Key: ["{secret}"]"#),
            format!(r#"X-Api-Key: [1, "{secret}"]"#),
            format!(r#"X-Api-Key: [{{"key": "{secret}"}}]"#),
            format!(r#"X-Api-Key: [["{secret}"]]"#),
            format!("X-Api-Key: [1,\n  \"{secret}\"\n]"),
            format!("X-Api-Key: [{{\n  \"key\": \"{secret}\"\n}}]"),
            format!("X-Api-Key: [[\n  \"{secret}\"\n]]"),
            format!("X-Api-Key: [1,\r\n\t\"{secret}\"\r\n]"),
            format!(r#"X-Api-Key: ["a\"b", "{secret}"]"#),
            format!(r#"X-Api-Key: ["a\\", "{secret}"]"#),
            format!(r#"X-Api-Key: [1, "{secret}"#),
            format!(r#"X-Api-Key: [1, "{secret}\"#),
            format!(r#"X-Api-Key: ["{secret}", "#),
            format!(r#"X-Api-Key: [1, "{secret}"] status=401"#),
        ];

        for header in inner_headers {
            let inner_obj = json!({ "log": header, "ok": true });
            for inner_str in [
                serde_json::to_string(&inner_obj).expect("serialize inner compact"),
                serde_json::to_string_pretty(&inner_obj).expect("serialize inner pretty"),
            ] {
                let outer_obj = json!({ "raw": inner_str, "ok": 1 });
                for payload in [
                    serde_json::to_string(&outer_obj).expect("serialize outer compact"),
                    serde_json::to_string_pretty(&outer_obj).expect("serialize outer pretty"),
                ] {
                    let once = redact_request_text(&payload);
                    assert!(
                        !once.contains(secret),
                        "secret leaked in double-serialized matrix: {payload} -> {once}"
                    );
                    assert!(
                        once.contains(REDACTED),
                        "missing placeholder in double-serialized matrix: {payload} -> {once}"
                    );
                    let outer: Value = serde_json::from_str(&once)
                        .expect("outer double-serialized JSON must stay valid");
                    assert_eq!(outer["ok"], 1);
                    let unwrapped = outer["raw"].as_str().expect("raw string must remain");
                    let inner: Value = serde_json::from_str(unwrapped)
                        .expect("inner double-serialized JSON must stay valid");
                    assert_eq!(inner["ok"], true);
                    assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
                }
            }
        }
    }

    #[test]
    fn redacts_escaped_double_pem_with_bare_or_even_backslash_inline_quotes() {
        let key_body = "MIIEvQIBADANBgkqhkiG9w0BAQE";

        let literal_nl_cases = [
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- "note", \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"raw: \"-----BEGIN PRIVATE KEY----- "note", \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"raw: \"[REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \\"note", \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- ""note, \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \""note, \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- \\""note, \nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
            (
                r#"parse failed near \": -----BEGIN PRIVATE KEY----- "\nMIIEvQIBADANBgkqhkiG9w0BAQE"#,
                r#"parse failed near \": [REDACTED_PRIVATE_KEY]"#,
            ),
        ];

        for (input, expected) in literal_nl_cases {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(key_body), "{expected}");
            assert!(!expected.contains("note"), "{expected}");
        }

        let real_nl_cases = [
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \"note\", \nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "raw: \\\"-----BEGIN PRIVATE KEY----- \"note\", \nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \\\\\"note\", \nMIIEvQIBADANBgkqhkiG9w0BAQE",
            "parse failed near \\\": -----BEGIN PRIVATE KEY----- \"note\", \nabcdefgh",
        ];

        for input in real_nl_cases {
            let scrubbed = redact_request_text(input);
            assert!(
                scrubbed.contains(REDACTED_PRIVATE_KEY),
                "missing placeholder for {input:?} -> {scrubbed:?}"
            );
            assert!(
                !scrubbed.contains(key_body) && !scrubbed.contains("abcdefgh"),
                "key body leaked for {input:?} -> {scrubbed:?}"
            );
            assert!(
                !scrubbed.contains("note"),
                "inline quote closed PEM early for {input:?} -> {scrubbed:?}"
            );
            assert_eq!(redact_request_text(&scrubbed), scrubbed);
        }

        // Valid JSON-escaped and outer-delimited PEM strings still close cleanly without
        // swallowing enclosing JSON structure.
        for (input, expected) in [
            (
                r#"{\"body\": \"-----BEGIN PRIVATE KEY----- \\\"note\\\", \\nMIIEvQIBADANBgkqhkiG9w0BAQE\", \"ok\": true}"#,
                r#"{\"body\": \"[REDACTED_PRIVATE_KEY]\", \"ok\": true}"#,
            ),
            (
                r#"\"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQE"}, "ok": true}"#,
                r#"\"[REDACTED_PRIVATE_KEY]"}, "ok": true}"#,
            ),
            (
                r#"\"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQE\\", "ok": true}"#,
                r#"\"[REDACTED_PRIVATE_KEY]", "ok": true}"#,
            ),
            (
                r#"\"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQE\""}"#,
                r#"\"[REDACTED_PRIVATE_KEY]\""}"#,
            ),
        ] {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(key_body), "{expected}");
        }
    }

    #[test]
    fn redacts_thousands_of_truncated_json_headers_and_double_serialized_arrays_in_linear_time() {
        let count = 5_000usize;
        let mut truncated_array = String::with_capacity(count * 24);
        truncated_array.push('[');
        for i in 0..count {
            if i > 0 {
                truncated_array.push(',');
            }
            truncated_array.push_str(r#""X-Api-Key: [1, ""#);
        }
        truncated_array.push(']');

        let started = std::time::Instant::now();
        let scrubbed = redact_request_text(&truncated_array);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "truncated JSON header array scan took too long (expected O(N)): {elapsed:?}"
        );
        let parsed: Value =
            serde_json::from_str(&scrubbed).expect("truncated JSON array must stay valid");
        assert_eq!(parsed.as_array().map(Vec::len), Some(count));
        assert_eq!(parsed[0], "X-Api-Key: [REDACTED]");
        assert_eq!(parsed[count - 1], "X-Api-Key: [REDACTED]");
        assert_eq!(redact_request_text(&scrubbed), scrubbed);

        // Large double-serialized payload with thousands of header arrays.
        let mut inner_logs = Vec::with_capacity(1_000);
        for i in 0..1_000usize {
            inner_logs.push(format!(r#"X-Api-Key: [1, "secret_{i}"]"#));
        }
        let inner_json = serde_json::to_string(&json!({ "logs": inner_logs })).expect("inner");
        let double_json =
            serde_json::to_string(&json!({ "raw": inner_json, "ok": 1 })).expect("double");
        let started_double = std::time::Instant::now();
        let scrubbed_double = redact_request_text(&double_json);
        let double_elapsed = started_double.elapsed();
        assert!(
            double_elapsed < std::time::Duration::from_secs(2),
            "double-serialized array scan took too long (expected O(N)): {double_elapsed:?}"
        );
        assert!(!scrubbed_double.contains("secret_0"));
        assert!(!scrubbed_double.contains("secret_999"));
        let outer: Value = serde_json::from_str(&scrubbed_double).expect("outer valid JSON");
        let inner: Value = serde_json::from_str(outer["raw"].as_str().expect("raw string"))
            .expect("inner valid JSON");
        assert_eq!(inner["logs"][0], "X-Api-Key: [REDACTED]");
        assert_eq!(inner["logs"][999], "X-Api-Key: [REDACTED]");
        assert_eq!(redact_request_text(&scrubbed_double), scrubbed_double);
    }

    #[test]
    fn preserves_outer_and_inner_json_for_double_serialized_truncated_header_arrays() {
        let exact_repros = [
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, \", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [{\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, \\\\\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [\\\\\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, \\\\\\\\\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [[\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [{}, \", \"ok\": true}", "ok": 1}"#,
        ];

        for input in exact_repros {
            let once = redact_request_text(input);
            let outer: Value =
                serde_json::from_str(&once).expect("outer JSON must stay valid after redaction");
            assert_eq!(outer["ok"], 1, "outer ok damaged for {input} -> {once}");
            let inner_raw = outer["raw"].as_str().expect("raw must stay a JSON string");
            let inner: Value = serde_json::from_str(inner_raw).unwrap_or_else(|e| {
                panic!("inner JSON invalid ({e}) for {input} -> {once} (raw={inner_raw:?})")
            });
            assert_eq!(inner["ok"], true, "inner ok damaged for {inner_raw}");
            assert_eq!(inner["log"], "X-Api-Key: [REDACTED]");
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
        }

        // Standalone escaped-JSON fragments keep their enclosing escaped structure intact.
        for (input, expected) in [
            (
                r#"{\"log\": \"X-Api-Key: [1, \", \"ok\": true}"#,
                r#"{\"log\": \"X-Api-Key: [REDACTED]\", \"ok\": true}"#,
            ),
            (
                r#"{\"log\": \"X-Api-Key: [\", \"ok\": true}"#,
                r#"{\"log\": \"X-Api-Key: [REDACTED]\", \"ok\": true}"#,
            ),
            (
                r#"{\"log\": \"X-Api-Key: [{\", \"ok\": true}"#,
                r#"{\"log\": \"X-Api-Key: [REDACTED]\", \"ok\": true}"#,
            ),
            (
                r#"{\"log\": \"X-Api-Key: [1, \\\\\", \"ok\": true}"#,
                r#"{\"log\": \"X-Api-Key: [REDACTED]\", \"ok\": true}"#,
            ),
            (
                r#"{\"logs\": [\"X-Api-Key: [1, \", \"ok\"]}"#,
                r#"{\"logs\": [\"X-Api-Key: [REDACTED]\", \"ok\"]}"#,
            ),
            (
                r#"{\"X-Api-Key: [1, \": \"val\"}"#,
                r#"{\"X-Api-Key: [REDACTED]\": \"val\"}"#,
            ),
            (
                "{\\\"log\\\": \\\"X-Api-Key: [1, \\\"}\nnormal next line",
                "{\\\"log\\\": \\\"X-Api-Key: [REDACTED]\\\"}\nnormal next line",
            ),
        ] {
            assert_redacts_idempotently(input, expected);
        }

        // Full double-serialization matrix across truncated array shapes, container shapes,
        // and compact/pretty inner × outer JSON serialization.
        let long_key = "k".repeat(400);
        let truncated_headers = [
            "X-Api-Key: [",
            "X-Api-Key: [1, ",
            "X-Api-Key: [1,\n",
            "X-Api-Key: [{",
            "X-Api-Key: [[",
            "X-Api-Key: [{}, ",
            r"X-Api-Key: [1, \",
            r"X-Api-Key: [\",
            r"X-Api-Key: [1, \\",
            "X-Api-Key: [1, 2",
        ];

        for header in truncated_headers {
            let mut key_obj = serde_json::Map::new();
            key_obj.insert(header.to_owned(), json!("val"));
            let mut multi_key_obj = serde_json::Map::new();
            multi_key_obj.insert(header.to_owned(), json!("val"));
            multi_key_obj.insert("next".to_owned(), json!(1));
            let mut long_sibling_obj = serde_json::Map::new();
            long_sibling_obj.insert("log".to_owned(), json!(header));
            long_sibling_obj.insert(long_key.clone(), json!(true));

            let inner_values = vec![
                json!({ "log": header, "ok": true }),
                json!({ "ok": true, "log": header }),
                Value::Object(long_sibling_obj),
                json!({ "logs": [header, "ok"] }),
                json!([header, "second"]),
                json!([header, "say \"hi\""]),
                json!([header, 123]),
                json!([header, -0.5e2]),
                json!([header, true]),
                json!([header, false]),
                json!([header, null]),
                json!([header, { "nested": 1 }]),
                json!([header, [1, 2]]),
                json!([header]),
                json!({ "a": [{ "log": header }], "b": true }),
                json!({ "a": [{ "log": header }] }),
                Value::Object(key_obj),
                Value::Object(multi_key_obj),
                json!(header),
            ];

            for inner_val in inner_values {
                for inner_str in [
                    serde_json::to_string(&inner_val).expect("compact inner json"),
                    serde_json::to_string_pretty(&inner_val).expect("pretty inner json"),
                ] {
                    let outer_val = json!({ "raw": inner_str, "ok": 1 });
                    for payload in [
                        serde_json::to_string(&outer_val).expect("compact outer json"),
                        serde_json::to_string_pretty(&outer_val).expect("pretty outer json"),
                    ] {
                        let once = redact_request_text(&payload);
                        let outer: Value = serde_json::from_str(&once).unwrap_or_else(|e| {
                            panic!("outer JSON invalid ({e}) for {payload} -> {once}")
                        });
                        assert_eq!(outer["ok"], 1);
                        let unwrapped = outer["raw"].as_str().expect("raw string must remain");
                        let inner: Value = serde_json::from_str(unwrapped).unwrap_or_else(|e| {
                            panic!("inner JSON invalid ({e}) for {payload} -> {once} (raw={unwrapped:?})")
                        });
                        assert!(
                            unwrapped.contains(REDACTED),
                            "missing [REDACTED] in unwrapped inner JSON: {payload} -> {unwrapped}"
                        );
                        let _ = inner;
                        assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
                    }
                }
            }
        }
    }

    #[test]
    fn redacts_non_json_lines_with_preceding_quote_or_escaped_quote_without_leaking_secrets() {
        let secret = "real_secret_token_12345";

        let raw_stray_quote_repros = [
            (
                r#"err " X-Api-Key: ["],", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: ["},", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [",", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [":", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"msg='hello "world' X-Api-Key: ["],", "real_secret_token_12345"]"#,
                r#"msg='hello "world' X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",{", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",true,", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, 2 "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            // Extended adversarial punctuation & quote-alignment variants.
            (
                r#"err " X-Api-Key: [1, ",true ", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",false,", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",null,", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",123 ", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",true,true,true,123,", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",{}", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",{},", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",[]", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",[true]", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",[1, 2]", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",{", ":1}", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",{", ":1,", ":2", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [",", ":1}", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [",", ",", ",", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, "", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"msg='hello "world' X-Api-Key: [1, 2 "real_secret_token_12345"]"#,
                r#"msg='hello "world' X-Api-Key: [REDACTED]"#,
            ),
        ];

        for (input, expected) in raw_stray_quote_repros {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "{expected}");
        }

        // Same attacks with a stray `\"` inside a single-serialized JSON string.
        let escaped_stray_quote_repros = [
            r#"{"raw": "err \" X-Api-Key: [\"],\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [\"},\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [\",\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [\":\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \",{\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \",true,\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [\"\n  \"real_secret_token_12345\"]"}"#,
        ];

        for input in escaped_stray_quote_repros {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "input must be valid JSON: {input}"
            );
            let once = redact_request_text(input);
            assert!(!once.contains(secret), "secret leaked: {input} -> {once}");
            assert!(
                serde_json::from_str::<Value>(&once).is_ok(),
                "output must remain valid JSON: {input} -> {once}"
            );
            assert_eq!(once, r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#);
            assert_eq!(redact_request_text(&once), once);
        }

        // Valid single-serialized JSON object keys with sibling keys still remain valid JSON.
        for (input, expected) in [
            (
                r#"{"X-Api-Key: [1, ": "ok", "next": 1}"#,
                r#"{"X-Api-Key: [REDACTED]": "ok", "next": 1}"#,
            ),
            (
                r#"{"X-Api-Key: [1, 2": "ok", "next": 1}"#,
                r#"{"X-Api-Key: [REDACTED]": "ok", "next": 1}"#,
            ),
            (
                r#"["X-Api-Key: [1, ", true, "ok"]"#,
                r#"["X-Api-Key: [REDACTED]", true, "ok"]"#,
            ),
        ] {
            assert_redacts_idempotently(input, expected);
            assert!(serde_json::from_str::<Value>(expected).is_ok());
        }
    }

    #[test]
    fn redacts_single_serialized_multiline_escaped_quote_header_arrays_without_leaking() {
        let secret = "secret_val_12345";

        // Exact Round 5 Finding 3 reproducers.
        for input in [
            r#"{"raw": "X-Api-Key: [1,\n  \\\"secret_val_12345\\\"\n]"}"#,
            r#"{"raw": "X-Api-Key: [\n  \\\"secret_val_12345\\\"\n]"}"#,
        ] {
            assert!(serde_json::from_str::<Value>(input).is_ok());
            assert_redacts_idempotently(input, r#"{"raw": "X-Api-Key: [REDACTED]"}"#);
        }

        // Extended single-serialized multiline `\"...\"` snippets (compact & pretty outer JSON).
        let raw_snippets = [
            format!("X-Api-Key: [1,\n  \\\"{secret}\\\"\n]"),
            format!("X-Api-Key: [\n  \\\"{secret}\\\"\n]"),
            format!("X-Api-Key: [\r\n\t\\\"{secret}\\\"\r\n]"),
            format!("X-Api-Key: [{{\n  \\\"key\\\": \\\"{secret}\\\"\n}}]"),
            format!("X-Api-Key: [[\n  \\\"{secret}\\\"\n]]"),
            format!("X-Api-Key: [1,\n  \\\"{secret}\\\"\n]\nAccept: text/plain"),
            format!("err \" X-Api-Key: [1,\n  \\\"{secret}\\\"\n]"),
            format!("X-Api-Key: [1,\n  \\\"line1\n{secret}\\\"\n]"),
        ];

        for snippet in raw_snippets {
            let obj = json!({ "raw": snippet, "ok": true });
            for serialized in [
                serde_json::to_string(&obj).expect("compact json"),
                serde_json::to_string_pretty(&obj).expect("pretty json"),
            ] {
                let once = redact_request_text(&serialized);
                assert!(
                    !once.contains(secret),
                    "secret leaked for {serialized} -> {once}"
                );
                assert!(once.contains(REDACTED), "missing placeholder: {once}");
                let parsed: Value = serde_json::from_str(&once)
                    .unwrap_or_else(|e| panic!("invalid JSON ({e}) for {serialized} -> {once}"));
                assert_eq!(parsed["ok"], true);
                assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
            }
        }

        // Trailing next header line after closed multiline escaped-quote array is preserved.
        let with_next_header =
            r#"{"raw": "X-Api-Key: [1,\n  \\\"secret_val_12345\\\"\n]\nAccept: text/plain"}"#;
        let expected_next_header = r#"{"raw": "X-Api-Key: [REDACTED]\nAccept: text/plain"}"#;
        assert_redacts_idempotently(with_next_header, expected_next_header);
        assert!(serde_json::from_str::<Value>(expected_next_header).is_ok());
    }

    #[test]
    fn handles_adversarial_backslashes_repeated_commas_and_10k_truncated_arrays_in_linear_time() {
        // 1. 50,000 backslashes before closing quotes in single- and double-serialized arrays.
        let fifty_k_bs = "\\".repeat(50_000);
        let single_bs = format!(r#"{{"log": "X-Api-Key: [1, {fifty_k_bs}", "ok": true}}"#);
        let t0 = std::time::Instant::now();
        let scrubbed_single = redact_request_text(&single_bs);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "50k single-serialized backslashes took too long: {:?}",
            t0.elapsed()
        );
        let parsed_single: Value =
            serde_json::from_str(&scrubbed_single).expect("50k single JSON valid");
        assert_eq!(parsed_single["ok"], true);
        assert_eq!(parsed_single["log"], "X-Api-Key: [REDACTED]");

        let double_bs = format!(
            r#"{{"raw": "{{\"log\": \"X-Api-Key: [1, {fifty_k_bs}\", \"ok\": true}}", "ok": 1}}"#
        );
        let t1 = std::time::Instant::now();
        let scrubbed_double_bs = redact_request_text(&double_bs);
        assert!(
            t1.elapsed() < std::time::Duration::from_secs(2),
            "50k double-serialized backslashes took too long: {:?}",
            t1.elapsed()
        );
        let outer_bs: Value =
            serde_json::from_str(&scrubbed_double_bs).expect("50k double outer JSON valid");
        let inner_bs: Value = serde_json::from_str(outer_bs["raw"].as_str().expect("raw string"))
            .expect("50k double inner JSON valid");
        assert_eq!(inner_bs["ok"], true);
        assert_eq!(inner_bs["log"], "X-Api-Key: [REDACTED]");

        // 2. 10,000 truncated double-serialized header arrays.
        let count = 10_000usize;
        let inner_vec: Vec<&str> = vec!["X-Api-Key: [1, "; count];
        let inner_json = serde_json::to_string(&inner_vec).expect("serialize 10k inner");
        let outer_json =
            serde_json::to_string(&json!({ "raw": inner_json, "ok": 1 })).expect("serialize outer");
        let t2 = std::time::Instant::now();
        let scrubbed_10k = redact_request_text(&outer_json);
        assert!(
            t2.elapsed() < std::time::Duration::from_secs(3),
            "10k truncated double-serialized arrays took too long: {:?}",
            t2.elapsed()
        );
        let outer_10k: Value = serde_json::from_str(&scrubbed_10k).expect("10k outer valid");
        let inner_10k: Value = serde_json::from_str(outer_10k["raw"].as_str().expect("raw string"))
            .expect("10k inner valid");
        assert_eq!(inner_10k.as_array().map(Vec::len), Some(count));
        assert_eq!(inner_10k[0], "X-Api-Key: [REDACTED]");
        assert_eq!(inner_10k[count - 1], "X-Api-Key: [REDACTED]");

        // 3. Repeated quotes and commas after a stray quote (quadratic-rescanning regression check).
        let repeated_commas = format!(
            r#"err " X-Api-Key: [1, ",{}""real_secret_token_12345"]"#,
            "true,".repeat(10_000)
        );
        let t3 = std::time::Instant::now();
        let scrubbed_commas = redact_request_text(&repeated_commas);
        assert!(
            t3.elapsed() < std::time::Duration::from_secs(2),
            "10k repeated comma primitives took too long: {:?}",
            t3.elapsed()
        );
        assert!(!scrubbed_commas.contains("real_secret_token_12345"));

        let repeated_quoted_commas = format!(
            r#"err " X-Api-Key: [{} "real_secret_token_12345"]"#,
            r#"",", "#.repeat(5_000)
        );
        let t4 = std::time::Instant::now();
        let scrubbed_qcommas = redact_request_text(&repeated_quoted_commas);
        assert!(
            t4.elapsed() < std::time::Duration::from_secs(2),
            "5k repeated quoted commas took too long: {:?}",
            t4.elapsed()
        );
        assert!(!scrubbed_qcommas.contains("real_secret_token_12345"));
    }

    #[test]
    fn redacts_backslash_quote_runs_in_header_arrays_without_unconditional_truncation() {
        let secret = "real_secret_token_12345";

        // Exact single-serialized reproducers (non-value-position quotes & literal `\\n` before `\"`).
        let single_json_cases = [
            (
                r#"{"log": "X-Api-Key: [1, 2 \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [1, 2 \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [tag, k=\"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"raw": "X-Api-Key: [1,\\n  \"real_secret_token_12345\"\\n]", "ok": true}"#,
                r#"{"raw": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            // Embedded `]` inside non-value-position `\"...\"`, `\\\\\"...\"`, and `\\\"...\\\"`.
            (
                r#"{"log": "X-Api-Key: [1, 2 \"sec]real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, \\\\\"sec]real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\\"status=401"}"#,
                r#"{"log": "X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\\"first\", \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [\\\"first\", \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
        ];

        for (input, expected) in single_json_cases {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "input must be valid JSON: {input}"
            );
            assert_redacts_idempotently(input, expected);
            assert!(
                !expected.contains(secret),
                "secret leaked in single-serialized case: {input} -> {expected}"
            );
            assert!(
                serde_json::from_str::<Value>(expected).is_ok(),
                "output must stay valid JSON: {input} -> {expected}"
            );
        }

        // Exact double-serialized reproducers (non-value-position `\\\"` and `\\\\\\\"` `bs == 7`).
        let double_json_cases = [
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, 2 \\\"real_secret_token_12345\\\"]\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1,\\n  \\\\\\\"real_secret_token_12345\\\\\\\"\\n]\", \"ok\": true}", "ok": 1}"#,
            // Embedded `]` and truncated `\\\\\\\"` inside double-serialized JSON.
            r#"{"raw": "{\"log\": \"X-Api-Key: [1,\\n  \\\\\\\"sec]real_secret_token_12345\\\\\\\"\\n]\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1,\\n  \\\\\\\"unterminated_real_secret_token_12345\", \"ok\": true}", "ok": 1}"#,
            r#"{"raw": "{\"log\": \"X-Api-Key: [1, 2 \\\"sec]real_secret_token_12345\\\"]\", \"ok\": true}", "ok": 1}"#,
        ];

        for input in double_json_cases {
            let once = redact_request_text(input);
            assert!(!once.contains(secret), "secret leaked: {input} -> {once}");
            let outer: Value = serde_json::from_str(&once)
                .unwrap_or_else(|e| panic!("outer JSON invalid ({e}): {input} -> {once}"));
            assert_eq!(outer["ok"], 1);
            let inner_raw = outer["raw"].as_str().expect("raw string must remain");
            let inner: Value = serde_json::from_str(inner_raw)
                .unwrap_or_else(|e| panic!("inner JSON invalid ({e}): {inner_raw:?}"));
            assert_eq!(inner["ok"], true);
            assert_eq!(inner["log"], "X-Api-Key: [REDACTED]");
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
        }

        // Exact raw unserialized reproducers + mixed-quote & stray-quote raw cases.
        let raw_cases = [
            (
                r#"X-Api-Key: [1, 2 \"real_secret_token_12345\"]"#,
                "X-Api-Key: [REDACTED]",
            ),
            (
                r#"X-Api-Key: [1, \\"real_secret_token_12345"]"#,
                "X-Api-Key: [REDACTED]",
            ),
            (
                r#"err " X-Api-Key: [1, \\"real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"X-Api-Key: [\"first\", "real_secret_token_12345"]"#,
                "X-Api-Key: [REDACTED]",
            ),
            (
                r#"err " X-Api-Key: [\"first\", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"X-Api-Key: [1, 2\\\"status=401"real_secret_token_12345]"#,
                "X-Api-Key: [REDACTED]",
            ),
        ];

        for (input, expected) in raw_cases {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
        }
    }

    #[test]
    fn redacts_deeply_nested_stray_quote_header_arrays_fail_closed_in_linear_time() {
        let secret = "real_secret_token_12345";

        // Exact deep-nesting stray-quote reproducers (all must fail closed and redact the secret).
        let raw_deep_cases = [
            (
                r#"err " X-Api-Key: [1, ",[[[[[", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",[[[[[1", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",[[[[[1]]]]]", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"msg='hello "world' X-Api-Key: [1, ",[[[[[1", "real_secret_token_12345"]"#,
                r#"msg='hello "world' X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ":[1,[2,[3,[4,[5", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            // Nested object key chains exceeding old depth=4 limit.
            (
                r#"err " X-Api-Key: [1, ",{", ":{", ":{", ":{", ":{", ":1}}}}}", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
        ];

        for (input, expected) in raw_deep_cases {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
        }

        // Escaped `\"` deep-nesting reproducers inside valid outer JSON.
        for input in [
            r#"{"raw": "err \" X-Api-Key: [1, \",[[[[[1\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \",[[[[[1]]]]]\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \",[[[[[\", \"real_secret_token_12345\"]"}"#,
        ] {
            assert!(serde_json::from_str::<Value>(input).is_ok());
            let once = redact_request_text(input);
            assert!(!once.contains(secret), "secret leaked: {input} -> {once}");
            assert!(
                serde_json::from_str::<Value>(&once).is_ok(),
                "output must stay valid JSON: {once}"
            );
            assert_eq!(once, r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#);
            assert_eq!(redact_request_text(&once), once);
        }

        // Valid deeply nested JSON (20 levels deep, well above old depth=4) still preserves JSON.
        let deep_valid = format!(
            r#"{{"log": "X-Api-Key: [1, ", "deep": {}1{}}}"#,
            "[".repeat(20),
            "]".repeat(20)
        );
        let scrubbed_deep_valid = redact_request_text(&deep_valid);
        let parsed_deep: Value =
            serde_json::from_str(&scrubbed_deep_valid).expect("20-deep valid JSON must stay valid");
        assert_eq!(parsed_deep["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(
            redact_request_text(&scrubbed_deep_valid),
            scrubbed_deep_valid
        );

        // Pathological 10,000-deep `[` nesting after stray `"` must fail closed in O(N) without stack overflow.
        let deep_10k_unclosed = format!(
            r#"err " X-Api-Key: [1, ",{}1", "{secret}"]"#,
            "[".repeat(10_000)
        );
        let t0 = std::time::Instant::now();
        let scrubbed_10k = redact_request_text(&deep_10k_unclosed);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "10k deep unclosed `[` took too long: {:?}",
            t0.elapsed()
        );
        assert!(!scrubbed_10k.contains(secret));
        assert_eq!(scrubbed_10k, r#"err " X-Api-Key: [REDACTED]"#);

        let deep_10k_balanced = format!(
            r#"err " X-Api-Key: [1, ",{}1{}", "{secret}"]"#,
            "[".repeat(10_000),
            "]".repeat(10_000)
        );
        let t1 = std::time::Instant::now();
        let scrubbed_10k_bal = redact_request_text(&deep_10k_balanced);
        assert!(
            t1.elapsed() < std::time::Duration::from_secs(2),
            "10k deep balanced `[` took too long: {:?}",
            t1.elapsed()
        );
        assert!(!scrubbed_10k_bal.contains(secret));
        assert_eq!(scrubbed_10k_bal, r#"err " X-Api-Key: [REDACTED]"#);

        // 5,000 nested truncated header arrays (`[["X-Api-Key: [1, "], ...]`) must stay O(N).
        let nested_5k = format!(
            "[{}]",
            std::iter::repeat_n(r#"["X-Api-Key: [1, "]"#, 5_000)
                .collect::<Vec<_>>()
                .join(",")
        );
        let t2 = std::time::Instant::now();
        let scrubbed_nested_5k = redact_request_text(&nested_5k);
        assert!(
            t2.elapsed() < std::time::Duration::from_secs(2),
            "5k nested truncated arrays took too long: {:?}",
            t2.elapsed()
        );
        let parsed_5k: Value =
            serde_json::from_str(&scrubbed_nested_5k).expect("5k nested JSON must stay valid");
        assert_eq!(parsed_5k.as_array().map(Vec::len), Some(5_000));
        assert_eq!(parsed_5k[0][0], "X-Api-Key: [REDACTED]");
        assert_eq!(parsed_5k[4_999][0], "X-Api-Key: [REDACTED]");
    }

    #[test]
    fn preserves_double_serialized_ndjson_with_truncated_header_arrays() {
        let secret = "real_secret_token_12345";

        // Exact double-serialized NDJSON reproducers (compact, sibling field, pretty line 1).
        let ndjson_repros = [
            (
                r#"{"raw": "{\"log\": \"X-Api-Key: [1, \"}\n{\"ok\": true}", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]" }),
                    json!({ "ok": true }),
                ],
            ),
            (
                r#"{"raw": "{\"log\": \"X-Api-Key: [1, \", \"ok\": true}\n{\"next\": 1}", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]", "ok": true }),
                    json!({ "next": 1 }),
                ],
            ),
            (
                r#"{"raw": "{\n  \"log\": \"X-Api-Key: [1, \"\n}\n{\"ok\": true}", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]" }),
                    json!({ "ok": true }),
                ],
            ),
            // Extended NDJSON shapes: 3+ records, CRLF, empty `{}` / `[]`, trailing newline, array record.
            (
                r#"{"raw": "{\"log\": \"X-Api-Key: [1, \"}\r\n{\"a\": 1}\r\n{\"b\": 2}", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]" }),
                    json!({ "a": 1 }),
                    json!({ "b": 2 }),
                ],
            ),
            (
                r#"{"raw": "{\"log\": \"X-Api-Key: [1, \"}\n{}\n[]\n{\"ok\": true}\n", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]" }),
                    json!({}),
                    json!([]),
                    json!({ "ok": true }),
                ],
            ),
            (
                r#"{"raw": "{\"log\": \"X-Api-Key: [1, \", \"a\": [1, 2]}\n[3, 4]", "ok": 1}"#,
                vec![
                    json!({ "log": "X-Api-Key: [REDACTED]", "a": [1, 2] }),
                    json!([3, 4]),
                ],
            ),
        ];

        for (input, expected_records) in ndjson_repros {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "NDJSON input must be valid outer JSON: {input}"
            );
            let once = redact_request_text(input);
            let outer: Value = serde_json::from_str(&once)
                .unwrap_or_else(|e| panic!("outer JSON invalid ({e}): {input} -> {once}"));
            assert_eq!(outer["ok"], 1);
            let raw = outer["raw"].as_str().expect("raw string must remain");
            let parsed_records: Vec<Value> = serde_json::Deserializer::from_str(raw)
                .into_iter::<Value>()
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_else(|e| panic!("inner NDJSON invalid ({e}): {raw:?}"));
            assert_eq!(
                parsed_records, expected_records,
                "inner NDJSON records mismatch for {input}"
            );
            assert_eq!(redact_request_text(&once), once, "not idempotent: {once}");
        }

        // Adversarial stray `\"` + `]\n` payloads must still fail closed and redact the secret.
        let negative_cases = [
            r#"{"raw": "err \" X-Api-Key: [1, \"]\n\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \"]\n{\"a\": 1}\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \"]\n{\"a\": 1}, \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \"]\n[1, 2]\", \"real_secret_token_12345\"]"}"#,
            r#"{"raw": "err \" X-Api-Key: [1, \"]\n{}\n{}\n{}\", \"real_secret_token_12345\"]"}"#,
        ];
        for input in negative_cases {
            assert!(serde_json::from_str::<Value>(input).is_ok());
            let once = redact_request_text(input);
            assert!(!once.contains(secret), "secret leaked: {input} -> {once}");
            assert!(
                serde_json::from_str::<Value>(&once).is_ok(),
                "outer JSON must stay valid: {once}"
            );
            assert_eq!(once, r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#);
            assert_eq!(redact_request_text(&once), once);
        }

        // 2,000-record double-serialized NDJSON with truncated header arrays stays O(N) and valid.
        let ndjson_count = 2_000usize;
        let inner_ndjson = std::iter::repeat_n(r#"{"log": "X-Api-Key: [1, "}"#, ndjson_count)
            .collect::<Vec<_>>()
            .join("\n");
        let outer_ndjson =
            serde_json::to_string(&json!({ "raw": inner_ndjson, "ok": 1 })).expect("outer");
        let started = std::time::Instant::now();
        let scrubbed = redact_request_text(&outer_ndjson);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "2k double-serialized NDJSON took too long: {:?}",
            started.elapsed()
        );
        let outer: Value = serde_json::from_str(&scrubbed).expect("outer NDJSON valid");
        let raw = outer["raw"].as_str().expect("raw string");
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).expect("each inner NDJSON line must be valid"))
            .collect();
        assert_eq!(lines.len(), ndjson_count);
        assert_eq!(lines[0]["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(lines[ndjson_count - 1]["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(redact_request_text(&scrubbed), scrubbed);
    }

    #[test]
    fn redacts_full_json_tail_without_alpha_hops_fail_open_bypass() {
        let secret = "real_secret_token_12345";
        let raw_secret = "my_raw_secret_12345";

        // Exact raw Finding 1 reproducers plus colon-prefixed variants that force
        // `in_json_double == true` and exercise full-tail `validate_json_tail_after_delim`.
        let raw_cases = [
            (
                r#"err " X-Api-Key: [",", true, ",", true, ",", true, ",", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err: " X-Api-Key: [",", true, ",", true, ",", true, ",", "real_secret_token_12345"]"#,
                r#"err: " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [1, ",", true, ":1,", true, ":2,", true, ":3", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err: " X-Api-Key: [1, ",", true, ":1,", true, ":2,", true, ":3", "real_secret_token_12345"]"#,
                r#"err: " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"msg='hello "world' X-Api-Key: [",", true, ",", true, ",", true, ",", "real_secret_token_12345"]"#,
                r#"msg='hello "world' X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"err " X-Api-Key: [",", my_raw_secret_12345] log "," a "," b "," c"#,
                r#"err " X-Api-Key: [REDACTED] log "," a "," b "," c"#,
            ),
            (
                r#"err: " X-Api-Key: [",", my_raw_secret_12345] log "," a "," b "," c"#,
                r#"err: " X-Api-Key: [REDACTED] log "," a "," b "," c"#,
            ),
        ];

        for (input, expected) in raw_cases {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
            assert!(
                !expected.contains(raw_secret),
                "raw secret leaked: {expected}"
            );
        }

        // Exact valid-outer-JSON Finding 1 reproducers plus colon-prefixed variants that force
        // `in_json_escaped_double == true` and validate full escaped JSON tails.
        let outer_json_cases = [
            (
                r#"{"raw": "err \" X-Api-Key: [\",\", true, \",\", true, \",\", true, \",\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err: \" X-Api-Key: [\",\", true, \",\", true, \",\", true, \",\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err: \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [1, \",{\"a\": 1, \"b\": 2, \"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err: \" X-Api-Key: [1, \",{\"a\": 1, \"b\": 2, \"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err: \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [1, \",[\"a\", \"b\", \"c\", \"d\"]\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err: \" X-Api-Key: [1, \",[\"a\", \"b\", \"c\", \"d\"]\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err: \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [1, \"]\n{\"a\": 1}\n{\"b\": 2}\n{\"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err: \" X-Api-Key: [1, \"]\n{\"a\": 1}\n{\"b\": 2}\n{\"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err: \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [1, \"]\n{\"a\": 1, \"b\": 2, \"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]"}"#,
            ),
            (
                r#"{"raw": "err: \" X-Api-Key: [1, \"]\n{\"a\": 1, \"b\": 2, \"c\": 3}\", \"real_secret_token_12345\"]"}"#,
                r#"{"raw": "err: \" X-Api-Key: [REDACTED]"}"#,
            ),
        ];

        for (input, expected) in outer_json_cases {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "input must be valid JSON: {input}"
            );
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
            assert!(
                serde_json::from_str::<Value>(expected).is_ok(),
                "output must remain valid JSON: {expected}"
            );
        }

        // Valid single-serialized, double-serialized, and double-serialized NDJSON payloads with
        // many alphabetic sibling keys/elements remain valid JSON & NDJSON after full-tail validation.
        let valid_single = r#"{"log": "X-Api-Key: [1, ", "a": "alpha", "b": "beta", "c": "gamma", "d": ["x", "y", "z"]}"#;
        let scrubbed_single = redact_request_text(valid_single);
        let parsed_single: Value =
            serde_json::from_str(&scrubbed_single).expect("valid single JSON");
        assert_eq!(parsed_single["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(parsed_single["d"], json!(["x", "y", "z"]));
        assert_eq!(redact_request_text(&scrubbed_single), scrubbed_single);

        let valid_double = r#"{"raw": "{\"log\": \"X-Api-Key: [1, \", \"a\": 1, \"b\": 2, \"c\": 3}\n{\"d\": \"ok\"}\n{\"e\": \"still_ok\"}", "ok": true}"#;
        let scrubbed_double = redact_request_text(valid_double);
        let outer: Value = serde_json::from_str(&scrubbed_double).expect("outer JSON valid");
        assert_eq!(outer["ok"], true);
        let records: Vec<Value> =
            serde_json::Deserializer::from_str(outer["raw"].as_str().expect("raw string"))
                .into_iter::<Value>()
                .collect::<Result<Vec<_>, _>>()
                .expect("inner NDJSON valid");
        assert_eq!(
            records,
            vec![
                json!({ "log": "X-Api-Key: [REDACTED]", "a": 1, "b": 2, "c": 3 }),
                json!({ "d": "ok" }),
                json!({ "e": "still_ok" }),
            ]
        );
        assert_eq!(redact_request_text(&scrubbed_double), scrubbed_double);
    }

    #[test]
    fn redacts_mixed_level_quotes_and_quoted_key_backslash_arrays_fail_closed() {
        let secret = "real_secret_token_12345";

        // Exact valid single-serialized JSON Finding 2 reproducers (plus stray-quote variant).
        let single_json_cases = [
            (
                r#"{"log": "X-Api-Key: [\\\"first\", \\\"sec]ret\\\", \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "X-Api-Key: [1, 2\\\"first\", \\\"sec]ret\\\", \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"log": "X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"raw": "err \" X-Api-Key: [\\\"first\", \"real_secret_token_12345\"]", "ok": true}"#,
                r#"{"raw": "err \" X-Api-Key: [REDACTED]", "ok": true}"#,
            ),
            (
                r#"{"log": "{'X-Api-Key': [1, \"a\", \"b]c\", \"real_secret_token_12345\"]}", "ok": true}"#,
                r#"{"log": "{'X-Api-Key': '[REDACTED]'}", "ok": true}"#,
            ),
        ];

        for (input, expected) in single_json_cases {
            assert!(
                serde_json::from_str::<Value>(input).is_ok(),
                "input must be valid JSON: {input}"
            );
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
            assert!(
                serde_json::from_str::<Value>(expected).is_ok(),
                "output must remain valid JSON: {expected}"
            );
        }

        // Exact valid double-serialized outer + inner JSON Finding 2 reproducer.
        let double_input = r#"{"raw": "{\"log\": \"X-Api-Key: [\\\\\\\"first\\\", \\\\\\\"sec]ret\\\\\\\", \\\"real_secret_token_12345\\\"]\", \"ok\": true}", "ok": 1}"#;
        let double_once = redact_request_text(double_input);
        assert!(
            !double_once.contains(secret),
            "secret leaked: {double_once}"
        );
        let double_outer: Value =
            serde_json::from_str(&double_once).expect("double outer JSON valid");
        assert_eq!(double_outer["ok"], 1);
        let double_inner: Value =
            serde_json::from_str(double_outer["raw"].as_str().expect("raw string"))
                .expect("double inner JSON valid");
        assert_eq!(double_inner["ok"], true);
        assert_eq!(double_inner["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(redact_request_text(&double_once), double_once);

        // Exact valid outer JSON escaped-key Finding 2 reproducer.
        let escaped_key_input = r#"{"raw": "{\"X-Api-Key\": [\\\"first\", \\\"sec]ret\\\", \"real_secret_token_12345\"]}", "ok": 1}"#;
        assert!(serde_json::from_str::<Value>(escaped_key_input).is_ok());
        let escaped_key_once = redact_request_text(escaped_key_input);
        assert!(
            !escaped_key_once.contains(secret),
            "secret leaked: {escaped_key_once}"
        );
        let escaped_key_outer: Value =
            serde_json::from_str(&escaped_key_once).expect("escaped-key outer JSON valid");
        assert_eq!(escaped_key_outer["ok"], 1);
        assert_eq!(redact_request_text(&escaped_key_once), escaped_key_once);

        // Valid double-serialized JSON with escaped quoted key and inner escaped quotes stays valid.
        let valid_escaped_key =
            r#"{"raw": "{\"X-Api-Key\": [\"a\\\"b]c\", \"real_secret_token_12345\"]}", "ok": 1}"#;
        let valid_escaped_once = redact_request_text(valid_escaped_key);
        assert!(!valid_escaped_once.contains(secret));
        let valid_outer: Value =
            serde_json::from_str(&valid_escaped_once).expect("valid escaped outer JSON");
        let valid_inner: Value =
            serde_json::from_str(valid_outer["raw"].as_str().expect("raw string"))
                .expect("valid escaped inner JSON");
        assert_eq!(valid_inner["X-Api-Key"], REDACTED);
        assert_eq!(redact_request_text(&valid_escaped_once), valid_escaped_once);

        // Exact raw & quoted-key Finding 2 reproducers (plus single-quoted key parity variants).
        let raw_and_quoted_cases = [
            (
                r#"X-Api-Key: [1, \"a]b", \"c]d\", "real_secret_token_12345"]"#,
                "X-Api-Key: [REDACTED]",
            ),
            (
                r#"X-Api-Key: [1, \\\"a\", \\\"b]c\\\", "real_secret_token_12345"]"#,
                "X-Api-Key: [REDACTED]",
            ),
            (
                r#"err " X-Api-Key: [\"first", "real_secret_token_12345"]"#,
                r#"err " X-Api-Key: [REDACTED]"#,
            ),
            (
                r#"{"X-Api-Key": [1, \"a\", "b]c", "real_secret_token_12345"]}"#,
                r#"{"X-Api-Key": "[REDACTED]"}"#,
            ),
            (
                r#"{"token": [1, \"a\", "b]c", "real_secret_token_12345"]}"#,
                r#"{"token": "[REDACTED]"}"#,
            ),
            (
                r#"{'X-Api-Key': [1, \'a\', 'b]c', 'real_secret_token_12345']}"#,
                r#"{'X-Api-Key': '[REDACTED]'}"#,
            ),
            (
                r#"{'token': [1, \'a\', 'b]c', 'real_secret_token_12345']}"#,
                r#"{'token': '[REDACTED]'}"#,
            ),
            (
                r#"{'X-Api-Key': [1, \'a]b', \'c]d\', 'real_secret_token_12345']}"#,
                r#"{'X-Api-Key': '[REDACTED]'"#,
            ),
        ];

        for (input, expected) in raw_and_quoted_cases {
            assert_redacts_idempotently(input, expected);
            assert!(!expected.contains(secret), "secret leaked: {expected}");
        }
    }

    #[test]
    fn json_tail_cache_scales_linearly_on_adversarial_chains_and_large_json() {
        // 1. 10,000 truncated single-serialized JSON arrays (valid JSON).
        let count_10k = 10_000usize;
        let single_10k = format!(
            "[{}]",
            std::iter::repeat_n(r#""X-Api-Key: [1, ""#, count_10k)
                .collect::<Vec<_>>()
                .join(",")
        );
        let t0 = std::time::Instant::now();
        let scrubbed_single_10k = redact_request_text(&single_10k);
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(2),
            "10k truncated single-serialized arrays took too long: {:?}",
            t0.elapsed()
        );
        let parsed_10k: Value =
            serde_json::from_str(&scrubbed_single_10k).expect("10k single JSON valid");
        assert_eq!(parsed_10k.as_array().map(Vec::len), Some(count_10k));
        assert_eq!(parsed_10k[0], "X-Api-Key: [REDACTED]");
        assert_eq!(parsed_10k[count_10k - 1], "X-Api-Key: [REDACTED]");

        // 2. 5,000 failing chains at empty stack (`["X-Api-Key: [1, ", "]"], ... BAD`).
        let failing_5k = format!(
            "{} BAD",
            std::iter::repeat_n(r#"["X-Api-Key: [1, ", "]"]"#, 5_000)
                .collect::<Vec<_>>()
                .join(",")
        );
        let t1 = std::time::Instant::now();
        let scrubbed_failing_5k = redact_request_text(&failing_5k);
        assert!(
            t1.elapsed() < std::time::Duration::from_secs(2),
            "5k failing empty-stack chains took too long: {:?}",
            t1.elapsed()
        );
        assert!(scrubbed_failing_5k.contains(REDACTED));

        // 3. 200-deep nested failing container chain (validates `valid_containers`/`failed_containers`).
        let nested_failing = format!(
            "{}{} BAD",
            std::iter::repeat_n(r#"["X-Api-Key: [1, ", "]"], [1, "#, 200).collect::<String>(),
            "1,".repeat(5_000)
        );
        let t2 = std::time::Instant::now();
        let scrubbed_nested_failing = redact_request_text(&nested_failing);
        assert!(
            t2.elapsed() < std::time::Duration::from_secs(2),
            "200-deep nested failing chain took too long: {:?}",
            t2.elapsed()
        );
        assert!(scrubbed_nested_failing.contains(REDACTED));

        // 4. 5,000 colon-prefixed failing `",", true` chains (exercises full-tail validation).
        let failing_true_chain = format!(
            r#"err: " X-Api-Key: [{} "real_secret_token_12345"]"#,
            r#"",", true, "#.repeat(5_000)
        );
        let t3 = std::time::Instant::now();
        let scrubbed_true_chain = redact_request_text(&failing_true_chain);
        assert!(
            t3.elapsed() < std::time::Duration::from_secs(2),
            "5k failing comma-true chain took too long: {:?}",
            t3.elapsed()
        );
        assert!(!scrubbed_true_chain.contains("real_secret_token_12345"));
        assert_eq!(scrubbed_true_chain, r#"err: " X-Api-Key: [REDACTED]"#);

        // 5. 5,000 failing double-serialized NDJSON records ending in invalid trailing token.
        let failing_ndjson = format!(
            r#"{{"raw": "{}\nBAD", "ok": 1}}"#,
            std::iter::repeat_n(r#"{\"log\": \"X-Api-Key: [1, \", \"x\": \"]\"}"#, 2_000)
                .collect::<Vec<_>>()
                .join(r"\n")
        );
        let t4 = std::time::Instant::now();
        let scrubbed_failing_ndjson = redact_request_text(&failing_ndjson);
        assert!(
            t4.elapsed() < std::time::Duration::from_secs(2),
            "2k failing double-serialized NDJSON took too long: {:?}",
            t4.elapsed()
        );
        assert!(scrubbed_failing_ndjson.contains(REDACTED));

        // 6. 50,000 backslashes before closing quote in valid single-serialized JSON.
        let fifty_k_bs = r"\\".repeat(25_000);
        let bs_payload = format!(r#"{{"log": "X-Api-Key: [1, {fifty_k_bs}", "ok": true}}"#);
        let t5 = std::time::Instant::now();
        let scrubbed_bs = redact_request_text(&bs_payload);
        assert!(
            t5.elapsed() < std::time::Duration::from_secs(2),
            "50k backslash payload took too long: {:?}",
            t5.elapsed()
        );
        let parsed_bs: Value = serde_json::from_str(&scrubbed_bs).expect("50k bs JSON valid");
        assert_eq!(parsed_bs["log"], "X-Api-Key: [REDACTED]");
        assert_eq!(parsed_bs["ok"], true);
    }
}
