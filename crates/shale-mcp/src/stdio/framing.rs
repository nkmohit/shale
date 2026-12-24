//! Reads and writes messages, one JSON document per line.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout};
use tokio::sync::{mpsc, watch};

use crate::error::McpError;
use crate::jsonrpc::{self, Incoming};
use crate::redact::scrubbed_preview;
use crate::transport::{LineRead, MAX_MESSAGE_BYTES, TransportEventSender, read_line_capped};

use super::{
    STDERR_DRAIN_GRACE, STDERR_MAX_LINE_BYTES, STDOUT_PREVIEW_BYTES, Shared, WriteOutcome, lock,
};

pub(super) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&closed| closed).await;
}

async fn write_line_or_shutdown(
    stdin: &mut tokio::process::ChildStdin,
    mut line: String,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> WriteOutcome {
    line.push('\n');
    tokio::select! {
        biased;
        () = wait_shutdown(shutdown_rx) => WriteOutcome::Shutdown,
        res = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        } => match res {
            Ok(()) => WriteOutcome::Written,
            Err(err) => WriteOutcome::Error(err),
        }
    }
}

pub(super) async fn writer_task(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::Receiver<String>,
    mut reply_rx: mpsc::Receiver<String>,
    mut shutdown_rx: watch::Receiver<bool>,
    shared: Arc<Shared>,
) {
    let mut reply_open = true;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let next_line = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown_rx) => break,
            cmd = rx.recv() => match cmd {
                Some(line) => line,
                None => break,
            },
            reply = reply_rx.recv(), if reply_open => match reply {
                Some(line) => line,
                None => {
                    reply_open = false;
                    continue;
                }
            }
        };
        match write_line_or_shutdown(&mut stdin, next_line, &mut shutdown_rx).await {
            WriteOutcome::Written => {}
            WriteOutcome::Shutdown => break,
            WriteOutcome::Error(err) => {
                tracing::debug!(error = %err, "mcp stdio write failed");
                shared.fail_all("failed to write to server stdin");
                break;
            }
        }
    }
    // Dropping stdin signals EOF to the child.
    drop(stdin);
}

pub(super) async fn stderr_task(stderr: ChildStderr, shared: Arc<Shared>) {
    let mut reader = BufReader::new(stderr);
    loop {
        match read_line_capped(&mut reader, STDERR_MAX_LINE_BYTES * 4).await {
            Ok(LineRead::Line(bytes)) => {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim_end_matches('\r');
                let scrubbed = shared.scrub(text);
                if !shared.withhold_output.load(Ordering::Relaxed) {
                    tracing::debug!(target: "shale_mcp::stderr", "{scrubbed}");
                }
                lock(&shared.stderr).push(&scrubbed);
            }
            Ok(LineRead::Oversized { total: n, .. }) => {
                lock(&shared.stderr).push(&format!("[stderr line of {n} bytes discarded]"));
            }
            Ok(LineRead::Eof) | Err(_) => break,
        }
    }
}

struct PrefixScanner<'a> {
    pub(super) bytes: &'a [u8],
    pos: usize,
}

impl<'a> PrefixScanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    pub(super) fn next(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(byte)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    /// Consumes the remainder of a JSON string after its opening `"` has already
    /// been consumed. Returns `None` if the string is truncated before its closing `"`.
    fn skip_string_body(&mut self) -> Option<()> {
        loop {
            match self.next()? {
                b'\\' => {
                    self.next()?;
                }
                b'"' => return Some(()),
                _ => {}
            }
        }
    }

    fn read_json_string(&mut self) -> Option<String> {
        self.skip_ws();
        let start = self.pos;
        if self.next() != Some(b'"') {
            return None;
        }
        self.skip_string_body()?;
        serde_json::from_slice::<String>(&self.bytes[start..self.pos]).ok()
    }

    /// Iteratively skips one complete JSON value without recursion.
    /// Returns `None` if the value is truncated before completing in `prefix`.
    fn skip_value(&mut self) -> Option<()> {
        self.skip_ws();
        match self.peek()? {
            b'"' => {
                self.next()?;
                self.skip_string_body()
            }
            b'{' | b'[' => {
                let mut depth: usize = 0;
                while let Some(b) = self.next() {
                    match b {
                        b'"' => self.skip_string_body()?,
                        b'{' | b'[' => depth = depth.checked_add(1)?,
                        b'}' | b']' => {
                            depth = depth.checked_sub(1)?;
                            if depth == 0 {
                                return Some(());
                            }
                        }
                        _ => {}
                    }
                }
                None
            }
            _ => {
                let start = self.pos;
                while let Some(b) = self.peek() {
                    if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']') {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos > start && self.peek().is_some() {
                    Some(())
                } else {
                    None
                }
            }
        }
    }

    /// Parses a top-level `"id"` value.
    ///
    /// Returns `Some(Some(id))` for a complete client id (unsigned integer or
    /// string-echoed unsigned integer, matching [`jsonrpc::RequestId::as_client_id`]),
    /// `Some(None)` for a complete non-client id (e.g. `null`, negative number,
    /// non-numeric string), and `None` if truncated at the prefix boundary.
    fn parse_client_id_value(&mut self) -> Option<Option<u64>> {
        self.skip_ws();
        match self.peek()? {
            b'"' => {
                let text = self.read_json_string()?;
                Some(text.parse::<u64>().ok())
            }
            b'0'..=b'9' => {
                let start = self.pos;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                // Require an explicit JSON delimiter after the digits so a
                // number truncated at the prefix boundary is never misread.
                let next = self.peek()?;
                if matches!(next, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}') {
                    let num_str = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                    if num_str.len() > 1 && num_str.starts_with('0') {
                        return None;
                    }
                    Some(num_str.parse::<u64>().ok())
                } else {
                    self.pos = start;
                    self.skip_value()?;
                    Some(None)
                }
            }
            _ => {
                self.skip_value()?;
                Some(None)
            }
        }
    }
}

/// Best-effort extraction of a top-level JSON-RPC response `id` from the
/// bounded leading prefix of an oversized stdout line.
///
/// Only top-level `"id"` members of a JSON object are considered:
/// * non-object lines (stray logs, banners, batches) return `None`;
/// * objects containing a top-level `"method"` (notifications or
///   server-initiated requests) return `None`;
/// * objects with a non-`"2.0"` `"jsonrpc"` version return `None`;
/// * nested `"id"` fields inside `"result"` / `"params"` / `"error"` are ignored.
#[must_use]
pub fn extract_oversized_response_id(prefix: &[u8]) -> Option<u64> {
    let mut scanner = PrefixScanner {
        bytes: prefix,
        pos: 0,
    };
    scanner.skip_ws();
    if scanner.next() != Some(b'{') {
        return None;
    }

    let mut found_id: Option<u64> = None;
    let mut invalid_jsonrpc = false;

    loop {
        scanner.skip_ws();
        if scanner.peek() == Some(b'}') {
            break;
        }
        let Some(key) = scanner.read_json_string() else {
            break;
        };
        scanner.skip_ws();
        if scanner.next() != Some(b':') {
            return None;
        }
        scanner.skip_ws();

        match key.as_str() {
            "method" => {
                // Notification or server-initiated request; never fail a client request.
                return None;
            }
            "jsonrpc" => {
                let version = scanner.read_json_string()?;
                if version != jsonrpc::JSONRPC_VERSION {
                    invalid_jsonrpc = true;
                }
            }
            "id" => match scanner.parse_client_id_value() {
                Some(id) => found_id = id,
                None => break,
            },
            _ => {
                if scanner.skip_value().is_none() {
                    break;
                }
            }
        }

        scanner.skip_ws();
        match scanner.peek() {
            Some(b',') => {
                scanner.pos += 1;
            }
            Some(b'}') => break,
            _ => break,
        }
    }

    if invalid_jsonrpc {
        return None;
    }
    found_id
}

pub(super) async fn reader_task(
    stdout: ChildStdout,
    shared: Arc<Shared>,
    reply_tx: mpsc::Sender<String>,
    shutdown_tx: watch::Sender<bool>,
    stderr_handle: tokio::task::JoinHandle<()>,
    events: TransportEventSender,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let line = match read_line_capped(&mut reader, MAX_MESSAGE_BYTES).await {
            Ok(LineRead::Line(line)) => line,
            Ok(LineRead::Oversized { total: n, prefix }) => {
                if let Some(id) = extract_oversized_response_id(&prefix) {
                    let matched = shared.fail_pending_oversized(id);
                    tracing::warn!(
                        bytes = n,
                        limit = MAX_MESSAGE_BYTES,
                        id,
                        matched,
                        "oversized mcp stdout line exceeded limit"
                    );
                } else {
                    tracing::warn!(
                        bytes = n,
                        limit = MAX_MESSAGE_BYTES,
                        "oversized mcp stdout line exceeded limit without a parseable client response id"
                    );
                }
                continue;
            }
            Ok(LineRead::Eof) => break,
            Err(err) => {
                tracing::debug!(error = %err, "mcp stdout read failed");
                break;
            }
        };
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let messages = match jsonrpc::parse_payload(trimmed) {
            Ok(messages) => messages,
            Err(err) => {
                // Startup banners and stray log lines are expected; skip them.
                if shared.withhold_output.load(Ordering::Relaxed) {
                    tracing::debug!("skipping non-json-rpc stdout line");
                    continue;
                }
                if tracing::enabled!(tracing::Level::DEBUG) {
                    let preview = scrubbed_preview(
                        &String::from_utf8_lossy(trimmed),
                        STDOUT_PREVIEW_BYTES,
                        |text| shared.scrub(text),
                    );
                    tracing::debug!(error = %err, line = %preview, "skipping non-json-rpc stdout line");
                }
                continue;
            }
        };
        for message in messages {
            dispatch(message, &shared, &reply_tx, &events);
        }
    }
    // Close stdin and reap the child promptly so exited processes never linger as zombies.
    let _ = shutdown_tx.send(true);
    shared.reap_child().await;
    let _ = tokio::time::timeout(STDERR_DRAIN_GRACE, stderr_handle).await;
    let tail = shared.tail();
    let reason = if tail.is_empty() {
        "server closed stdout".to_owned()
    } else {
        format!("server closed stdout (stderr: {tail})")
    };
    shared.fail_all(&reason);
    events.send_closed(reason);
}

fn dispatch(
    message: Incoming,
    shared: &Arc<Shared>,
    reply_tx: &mpsc::Sender<String>,
    events: &TransportEventSender,
) {
    match message {
        Incoming::Response { id, outcome } => {
            let Some(client_id) = id.as_ref().and_then(jsonrpc::RequestId::as_client_id) else {
                tracing::debug!("ignoring response with unmatched id");
                return;
            };
            let sender = lock(&shared.pending).map.remove(&client_id);
            match sender {
                Some(tx) => {
                    let _ = tx.send(outcome.map_err(McpError::from));
                }
                None => tracing::debug!(id = client_id, "response for unknown or abandoned id"),
            }
        }
        // Modern servers must not send requests, and modern clients must not
        // write responses.
        Incoming::Request { method, .. } if shared.modern.load(Ordering::Relaxed) => {
            tracing::debug!(method = %method, "ignoring request from modern mcp server");
        }
        Incoming::Request { id, method, params } => {
            if events.try_send_request(&id, &method, params, None) {
                return;
            }
            let reply = jsonrpc::reply_to_server_request(&id, &method);
            if let Ok(line) = serde_json::to_string(&reply)
                && let Err(err) = reply_tx.try_send(line)
            {
                tracing::warn!(
                    method = %method,
                    error = %err,
                    "dropping server-initiated request reply: stdio reply queue saturated"
                );
            }
        }
        Incoming::Notification { method, params } => {
            events.send_notification(method, params);
        }
    }
}
