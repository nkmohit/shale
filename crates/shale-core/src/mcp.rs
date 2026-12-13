//! Model Context Protocol (MCP) server configuration, tool specifications, and call records.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::ToolCallId;

/// Transport configuration for connecting to an MCP server.
///
/// Environment variables and HTTP headers are redacted in [`Debug`] output so
/// tokens or credentials are never emitted to logs.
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

impl fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { command, args, env } => {
                let redacted_env: BTreeMap<&str, &str> =
                    env.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Stdio")
                    .field("command", command)
                    .field("args", args)
                    .field("env", &redacted_env)
                    .finish()
            }
            Self::Http { url, headers } => {
                let redacted_headers: BTreeMap<&str, &str> =
                    headers.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Http")
                    .field("url", url)
                    .field("headers", &redacted_headers)
                    .finish()
            }
        }
    }
}

/// Configuration for a registered MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub transport: McpTransport,
    pub enabled: bool,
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

/// Schema specification of a tool exposed by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// User approval state for an MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolApprovalState {
    Pending,
    Approved,
    Denied { reason: String },
}

/// Execution result returned by a tool invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallOutput {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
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
        }
    }

    /// Wall-clock duration in milliseconds if the call has finished.
    #[must_use]
    pub fn duration_ms(&self) -> Option<u64> {
        let finished = self.finished_at?;
        let ms = (finished - self.started_at).num_milliseconds();
        Some(ms.max(0) as u64)
    }
}
