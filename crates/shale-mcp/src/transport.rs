//! Transport abstraction shared by the stdio and Streamable HTTP implementations.

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use crate::error::McpResult;

/// Maximum size of one JSON-RPC line/event/body accepted from a server.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// Asynchronous events surfaced by a transport outside of request/response.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportEvent {
    /// A server notification (`notifications/...`).
    Notification {
        method: String,
        params: Option<Value>,
    },
    /// The transport is permanently closed (process exit, EOF, ...).
    Closed(String),
}

/// A bidirectional JSON-RPC channel to one MCP server.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    /// Sends a request and resolves with its `result`. A JSON-RPC `error`
    /// response is returned as [`crate::McpError::Rpc`]. Dropping the future
    /// abandons the request and releases any bookkeeping for it.
    async fn request(&self, id: u64, method: &str, params: Option<Value>) -> McpResult<Value>;

    /// Sends a notification.
    async fn notify(&self, method: &str, params: Option<Value>) -> McpResult<()>;

    /// Records the negotiated protocol version (sent as a header over HTTP).
    fn set_protocol_version(&self, _version: &str) {}

    /// Gracefully terminates the connection. Idempotent.
    async fn shutdown(&self);

    /// Recent diagnostic output (e.g. the stderr tail of a subprocess).
    fn diagnostics(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Outcome of a bounded line read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    /// A complete line (without the trailing newline).
    Line(Vec<u8>),
    /// A line longer than the cap; its bytes were discarded. Holds the length.
    Oversized(usize),
    /// End of stream with no pending bytes.
    Eof,
}

/// Reads one `\n`-terminated line holding at most `cap` bytes in memory.
///
/// Longer lines are consumed and discarded so a misbehaving server cannot
/// exhaust memory, while the stream stays correctly framed afterwards.
pub(crate) async fn read_line_capped<R>(reader: &mut R, cap: usize) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut overflow = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if total == 0 {
                return Ok(LineRead::Eof);
            }
            return Ok(if overflow {
                LineRead::Oversized(total)
            } else {
                LineRead::Line(buf)
            });
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let chunk_len = newline.unwrap_or(available.len());
        total += chunk_len;
        if !overflow {
            if buf.len() + chunk_len > cap {
                overflow = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&available[..chunk_len]);
            }
        }
        let consumed = newline.map_or(available.len(), |pos| pos + 1);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(if overflow {
                LineRead::Oversized(total)
            } else {
                LineRead::Line(buf)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_lines_and_eof() {
        let mut r = BufReader::new(&b"one\ntwo\r\nlast"[..]);
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"one".to_vec())
        );
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"two\r".to_vec())
        );
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"last".to_vec())
        );
        assert_eq!(read_line_capped(&mut r, 64).await.unwrap(), LineRead::Eof);
    }

    #[tokio::test]
    async fn oversized_lines_are_discarded_and_framing_recovers() {
        let mut data = vec![b'x'; 100];
        data.extend_from_slice(b"\nok\n");
        let mut r = BufReader::with_capacity(8, &data[..]);
        assert_eq!(
            read_line_capped(&mut r, 10).await.unwrap(),
            LineRead::Oversized(100)
        );
        assert_eq!(
            read_line_capped(&mut r, 10).await.unwrap(),
            LineRead::Line(b"ok".to_vec())
        );
    }
}
