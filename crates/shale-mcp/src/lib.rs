//! Model Context Protocol (MCP) stdio and Streamable HTTP client for Shale.
//!
//! * [`jsonrpc`] — explicit JSON-RPC 2.0 message classification and builders.
//! * [`stdio`] / [`http`] — the two transports behind the [`Transport`] trait.
//! * [`McpClient`] — handshake, paginated tool discovery, `tools/call`.
//! * [`McpManager`] + [`approval`] — multi-server management and the explicit
//!   approval gate: a tool call is executed only after the exact
//!   [`shale_core::ToolCallId`] transitions `Pending → Approved`.

pub mod approval;
pub mod client;
pub mod error;
pub mod http;
pub mod jsonrpc;
pub mod manager;
pub mod output;
pub mod stdio;
pub mod transport;

pub use approval::{ApprovalError, ApprovalGate, MAX_ARGUMENT_BYTES};
pub use client::{ClientOptions, McpClient, PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
pub use error::{McpError, McpResult};
pub use manager::{DEFAULT_CALL_TIMEOUT, MAX_CALL_TIMEOUT, McpManager};
pub use output::{MAX_OUTPUT_BYTES, TRUNCATION_MARKER, format_tool_result, truncate_utf8};
pub use transport::{MAX_MESSAGE_BYTES, Transport, TransportEvent};
