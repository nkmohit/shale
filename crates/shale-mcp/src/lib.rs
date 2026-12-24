//! Model Context Protocol (MCP) stdio and Streamable HTTP client for Shale.
//!
//! * [`jsonrpc`] — explicit JSON-RPC 2.0 message classification and builders.
//! * [`stdio`] / [`http`] — the two transports behind the [`Transport`] trait.
//! * [`protocol`] / [`mirror`]: supported revisions and the modern HTTP headers.
//! * [`McpClient`] — era detection, handshake, paginated tool discovery, `tools/call`.
//! * [`elicitation`]: vets server requests for user input and holds them until
//!   the user answers.
//! * [`McpManager`] + [`approval`] — multi-server management and the explicit
//!   approval gate: a tool call is executed only after the exact
//!   [`shale_core::ToolCallId`] transitions `Pending → Approved`.

pub mod approval;
pub mod client;
pub mod elicitation;
pub mod error;
pub mod http;
mod http_stream;
pub mod jsonrpc;
pub mod manager;
pub mod mirror;
pub mod output;
pub mod protocol;
mod proxy_dns;
pub mod stdio;
mod subscription;
pub mod transport;

pub use approval::{ApprovalError, ApprovalGate, MAX_ARGUMENT_BYTES, MAX_ARGUMENT_DEPTH};
pub use client::{ClientOptions, DEFAULT_LIST_CHANGED_DEBOUNCE, DEFAULT_PROBE_TIMEOUT, McpClient};
pub use elicitation::{ELICITATION_TIMEOUT, ElicitationBroker, ElicitationError, RefusedForm};
pub use error::{McpError, McpResult};
pub use jsonrpc::{MAX_BATCH_SIZE, MAX_JSON_DEPTH, exceeds_json_depth};
pub use manager::{DEFAULT_CALL_TIMEOUT, MAX_CALL_TIMEOUT, MAX_CONSECUTIVE_FAILURES, McpManager};
pub use output::{
    DEFAULT_MODEL_TOOL_OUTPUT_PER_CALL_BYTES, DEFAULT_MODEL_TOOL_OUTPUT_TOTAL_BYTES,
    MAX_OUTPUT_BYTES, TOOL_OUTPUT_OMITTED_PREFIX, TRUNCATION_MARKER, ToolOutputBudget,
    ToolOutputBudgetReport, apply_tool_output_budget, format_tool_result, truncate_utf8,
};
pub use protocol::{MODERN_PROTOCOL_VERSIONS, PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
pub use transport::{
    LineRead, MAX_MESSAGE_BYTES, MAX_NOTIFICATION_METHOD_BYTES, MAX_NOTIFICATION_PARAMS_BYTES,
    MAX_SERVER_REQUEST_PARAMS_BYTES, OVERSIZED_PREFIX_BYTES, TRANSPORT_EVENT_QUEUE_CAP, Transport,
    TransportBinding, TransportEvent, TransportEventReceiver, TransportEventSender,
    read_line_capped, transport_event_channel,
};
