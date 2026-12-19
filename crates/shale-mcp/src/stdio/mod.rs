//! Stdio transport: newline-delimited JSON-RPC over a child process.
//!
//! Security properties:
//! * the command is executed directly (never through a shell);
//! * the child starts from a cleared environment containing only a small
//!   allow-list of host variables plus the server's configured `env`, so
//!   Shale's own provider API keys never reach MCP servers;
//! * stdout lines and stderr are bounded, and stderr is drained continuously
//!   by its own task and never parsed as JSON-RPC.

mod framing;
mod process;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fmt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{McpError, McpResult};
use crate::jsonrpc;
use crate::transport::{MAX_MESSAGE_BYTES, Transport, TransportEventSender};

pub use process::{StderrRing, augmented_path, build_child_env};

use framing::{reader_task, stderr_task, writer_task};
#[cfg(windows)]
use process::windows_job;
use process::{ManagedChild, collect_secret_redactions, resolve_command};

/// Grace period after closing stdin before escalating to `SIGTERM` (Unix) or
/// forceful termination (Windows).
///
/// Sized together with [`SHUTDOWN_TERM_GRACE`] and `REAP_KILL_WAIT` so
/// worst-case escalation completes within the desktop app's 2s drain budget.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// Grace period after sending `SIGTERM` to the child process group before
/// escalating to `SIGKILL`.
pub const SHUTDOWN_TERM_GRACE: Duration = Duration::from_millis(750);
/// Maximum wait after `SIGKILL` / job termination to reap the direct child
/// and process group before giving up.
const REAP_KILL_WAIT: Duration = Duration::from_millis(500);
/// Poll interval when waiting for remaining process-group descendants after
/// the direct child has already exited.
#[cfg(unix)]
const PROCESS_GROUP_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Short window after child exit to let `stderr_task` flush final error lines.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(50);
/// Capacity of the client-initiated writer command channel.
const WRITER_QUEUE_CAP: usize = 64;
/// Capacity of the decoupled server-initiated reply queue.
const SERVER_REPLY_QUEUE_CAP: usize = 64;
/// Maximum number of stderr lines retained for diagnostics.
pub const STDERR_MAX_LINES: usize = 200;
/// Maximum number of stderr bytes retained for diagnostics.
pub const STDERR_MAX_BYTES: usize = 64 * 1024;
const STDERR_MAX_LINE_BYTES: usize = 4 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

type PendingSender = oneshot::Sender<McpResult<Value>>;

#[derive(Default)]
struct PendingState {
    closed: Option<String>,
    map: HashMap<u64, PendingSender>,
}

struct Shared {
    pending: Mutex<PendingState>,
    stderr: Mutex<StderrRing>,
    redactions: Vec<String>,
    child: tokio::sync::Mutex<Option<ManagedChild>>,
}

impl Shared {
    fn scrub(&self, text: &str) -> String {
        if self.redactions.is_empty() {
            return text.to_owned();
        }
        let mut out = text.to_owned();
        for secret in &self.redactions {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[REDACTED]");
            }
        }
        out
    }

    fn tail(&self) -> String {
        let lines = lock(&self.stderr).snapshot();
        let start = lines.len().saturating_sub(5);
        lines[start..].join(" | ")
    }

    /// Marks the transport closed and fails every in-flight request.
    fn fail_all(&self, reason: &str) {
        let senders: Vec<PendingSender> = {
            let mut state = lock(&self.pending);
            if state.closed.is_none() {
                state.closed = Some(reason.to_owned());
            }
            state.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(Err(McpError::Closed(reason.to_owned())));
        }
    }

    /// Fails the single pending request identified by `id` with an explicit
    /// oversized-response error without affecting unrelated in-flight requests
    /// or closing the transport so framing can recover. Returns `true` if a
    /// matching pending request was found and failed.
    fn fail_pending_oversized(&self, id: u64) -> bool {
        let sender = lock(&self.pending).map.remove(&id);
        if let Some(tx) = sender {
            let _ = tx.send(Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES)));
            true
        } else {
            false
        }
    }

    /// Shuts down and reaps the child process tree (stdin EOF -> `SIGTERM` ->
    /// `SIGKILL` on Unix; Job Object close on Windows) so exited or hung
    /// subprocesses and grandchildren are never orphaned or left as zombies.
    async fn reap_child(&self) {
        let mut guard = self.child.lock().await;
        let Some(managed) = guard.take() else {
            return;
        };
        managed.shutdown_and_reap().await;
    }
}

struct PendingGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock(&self.shared.pending).map.remove(&self.id);
    }
}

enum WriteOutcome {
    Written,
    Shutdown,
    Error(std::io::Error),
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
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

/// JSON-RPC transport over the stdin/stdout of a child process.
pub struct StdioTransport {
    shared: Arc<Shared>,
    writer: mpsc::Sender<String>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.shared.child.try_lock() {
            drop(guard.take());
        }
    }
}

impl fmt::Debug for StdioTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pending = lock(&self.shared.pending);
        let stderr_lines = lock(&self.shared.stderr).len();
        f.debug_struct("StdioTransport")
            .field("pending_requests", &pending.map.len())
            .field("closed", &pending.closed.is_some())
            .field("stderr_lines", &stderr_lines)
            .finish()
    }
}

impl StdioTransport {
    /// Spawns `command` with `args` and starts the I/O tasks.
    pub fn spawn(
        command: &str,
        args: &[String],
        config_env: &BTreeMap<String, String>,
        events: TransportEventSender,
    ) -> McpResult<Arc<Self>> {
        if command.trim().is_empty() || command.contains('\0') {
            return Err(McpError::InvalidConfig("empty or invalid command".into()));
        }
        if args.iter().any(|a| a.contains('\0')) {
            return Err(McpError::InvalidConfig("argument contains NUL".into()));
        }
        let env = build_child_env(std::env::vars_os(), config_env)?;
        let path = env.get(OsStr::new("PATH")).cloned().unwrap_or_default();
        let program = resolve_command(command, &path)?;

        let mut cmd = Command::new(&program);
        cmd.args(args)
            .env_clear()
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = cmd.spawn().map_err(|e| McpError::Spawn {
            command: command.to_owned(),
            message: e.to_string(),
        })?;
        #[cfg(unix)]
        let pgid = child.id();
        #[cfg(windows)]
        let job =
            child.raw_handle().and_then(
                |handle| match windows_job::WindowsJobObject::assign_process(handle) {
                    Ok(job) => Some(job),
                    Err(err) => {
                        tracing::warn!(
                            command = %command,
                            error = %err,
                            "failed to assign MCP stdio child to Windows Job Object"
                        );
                        None
                    }
                },
            );
        let stdin = child.stdin.take().ok_or_else(|| McpError::Spawn {
            command: command.to_owned(),
            message: "stdin unavailable".into(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| McpError::Spawn {
            command: command.to_owned(),
            message: "stdout unavailable".into(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| McpError::Spawn {
            command: command.to_owned(),
            message: "stderr unavailable".into(),
        })?;

        let managed = ManagedChild {
            child: Some(child),
            tree_reaped: false,
            #[cfg(unix)]
            pgid,
            #[cfg(windows)]
            job,
        };

        let shared = Arc::new(Shared {
            pending: Mutex::new(PendingState::default()),
            stderr: Mutex::new(StderrRing::default()),
            redactions: collect_secret_redactions(config_env),
            child: tokio::sync::Mutex::new(Some(managed)),
        });
        let (writer_tx, writer_rx) = mpsc::channel::<String>(WRITER_QUEUE_CAP);
        let (reply_tx, reply_rx) = mpsc::channel::<String>(SERVER_REPLY_QUEUE_CAP);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        tokio::spawn(writer_task(
            stdin,
            writer_rx,
            reply_rx,
            shutdown_rx,
            Arc::clone(&shared),
        ));
        let stderr_handle = tokio::spawn(stderr_task(stderr, Arc::clone(&shared)));
        tokio::spawn(reader_task(
            stdout,
            Arc::clone(&shared),
            reply_tx,
            shutdown_tx.clone(),
            stderr_handle,
            events,
        ));

        Ok(Arc::new(Self {
            shared,
            writer: writer_tx,
            shutdown_tx,
        }))
    }

    async fn send_line(&self, line: String) -> McpResult<()> {
        if *self.shutdown_tx.borrow() {
            return Err(self.closed_error());
        }
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown_rx) => Err(self.closed_error()),
            res = self.writer.send(line) => res.map_err(|_| self.closed_error()),
        }
    }

    fn closed_error(&self) -> McpError {
        let reason = lock(&self.shared.pending)
            .closed
            .clone()
            .unwrap_or_else(|| "writer closed".to_owned());
        McpError::Closed(reason)
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn request(&self, id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        let (tx, rx) = oneshot::channel();
        {
            let mut state = lock(&self.shared.pending);
            if let Some(reason) = &state.closed {
                return Err(McpError::Closed(reason.clone()));
            }
            state.map.insert(id, tx);
        }
        let _guard = PendingGuard {
            shared: Arc::clone(&self.shared),
            id,
        };
        let line = serde_json::to_string(&jsonrpc::request(id, method, params))?;
        self.send_line(line).await?;
        rx.await.unwrap_or_else(|_| Err(self.closed_error()))
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> McpResult<()> {
        let line = serde_json::to_string(&jsonrpc::notification(method, params))?;
        self.send_line(line).await
    }

    async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.shared.reap_child().await;
        self.shared.fail_all("disconnected");
    }

    fn diagnostics(&self) -> Vec<String> {
        lock(&self.shared.stderr).snapshot()
    }
}
