//! Stdio transport: newline-delimited JSON-RPC over a child process.
//!
//! Security properties:
//! * the command is executed directly (never through a shell);
//! * the child starts from a cleared environment containing only a small
//!   allow-list of host variables plus the server's configured `env`, so
//!   Shale's own provider API keys never reach MCP servers;
//! * stdout lines and stderr are bounded, and stderr is drained continuously
//!   by its own task and never parsed as JSON-RPC.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{McpError, McpResult};
use crate::jsonrpc::{self, Incoming};
use crate::transport::{LineRead, MAX_MESSAGE_BYTES, Transport, TransportEvent, read_line_capped};

/// Grace period between closing stdin and killing the child.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// Maximum wait after `SIGKILL` to reap a child before giving up.
const REAP_KILL_WAIT: Duration = Duration::from_secs(2);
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

const ALLOWED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TERM",
    "TMPDIR",
    // Windows equivalents required for processes to start at all.
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PATHEXT",
    "COMSPEC",
];
const ALLOWED_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_allowed_host_var(name: &str) -> bool {
    let name = if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    ALLOWED_ENV_NAMES.contains(&name.as_str())
        || ALLOWED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Collects secret values from `config_env` to scrub from stderr diagnostics
/// and error messages. Safe allow-listed host variables (e.g. `PATH`, `HOME`)
/// and short values (`< 4` bytes) are excluded.
fn collect_secret_redactions(config_env: &BTreeMap<String, String>) -> Vec<String> {
    let mut secrets = Vec::new();
    for (key, value) in config_env {
        if is_allowed_host_var(key) {
            continue;
        }
        let trimmed = value.trim();
        if trimmed.len() >= 4 {
            secrets.push(trimmed.to_owned());
        }
        if let Some(token) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let token = token.trim();
            if token.len() >= 4 {
                secrets.push(token.to_owned());
            }
        }
    }
    // Longest first so compound values are replaced cleanly before substrings.
    secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    secrets.dedup();
    secrets
}

/// Directories appended to `PATH` so GUI-launched apps (which inherit a
/// minimal `PATH`) can still find common toolchains such as `npx` or `uvx`.
fn standard_user_bins(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    if let Some(home) = home {
        for rel in [".cargo/bin", ".local/bin", ".volta/bin", ".bun/bin"] {
            dirs.push(home.join(rel));
        }
    }
    dirs
}

/// Builds the `PATH` value for the child: host entries first, then any
/// standard user bin directories that are not already present.
#[must_use]
pub fn augmented_path(host_path: Option<&OsStr>, home: Option<&Path>) -> OsString {
    let mut entries: Vec<PathBuf> = host_path
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    for dir in standard_user_bins(home) {
        if !entries.contains(&dir) {
            entries.push(dir);
        }
    }
    std::env::join_paths(entries).unwrap_or_else(|_| host_path.unwrap_or_default().to_owned())
}

/// Computes the complete environment for an MCP subprocess.
///
/// Only allow-listed host variables are forwarded; `config_env` is applied
/// on top. Everything else (notably `*_API_KEY` variables) is dropped.
pub fn build_child_env<I>(
    host: I,
    config_env: &BTreeMap<String, String>,
) -> McpResult<BTreeMap<OsString, OsString>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env = BTreeMap::new();
    let mut host_path = None;
    let mut home = None;
    for (key, value) in host {
        let Some(name) = key.to_str() else { continue };
        if !is_allowed_host_var(name) {
            continue;
        }
        if name == "PATH" {
            host_path = Some(value.clone());
        }
        if name == "HOME" || name == "USERPROFILE" {
            home = Some(PathBuf::from(&value));
        }
        env.insert(key, value);
    }
    for (key, value) in config_env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(McpError::InvalidConfig(format!(
                "invalid environment variable `{key}`"
            )));
        }
        env.insert(OsString::from(key), OsString::from(value));
    }
    let configured_path = config_env.contains_key("PATH");
    if !configured_path {
        env.insert(
            OsString::from("PATH"),
            augmented_path(host_path.as_deref(), home.as_deref()),
        );
    }
    Ok(env)
}

/// Resolves `command` against `path` so a missing executable produces an
/// actionable error instead of an opaque spawn failure.
fn resolve_command(command: &str, path: &OsStr) -> McpResult<PathBuf> {
    let candidate = Path::new(command);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return if candidate.is_file() {
            Ok(candidate.to_path_buf())
        } else {
            Err(McpError::Spawn {
                command: command.to_owned(),
                message: "command not found: no such file".into(),
            })
        };
    }
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for dir in std::env::split_paths(path) {
        for ext in extensions {
            let full = dir.join(format!("{command}{ext}"));
            if full.is_file() {
                return Ok(full);
            }
        }
    }
    Err(McpError::Spawn {
        command: command.to_owned(),
        message: format!(
            "command not found: `{command}` is not on PATH. Install it or use an absolute path"
        ),
    })
}

/// Bounded ring buffer of recent stderr lines.
#[derive(Debug, Default)]
pub struct StderrRing {
    lines: VecDeque<String>,
    bytes: usize,
}

impl StderrRing {
    /// Appends a line, evicting the oldest lines to respect both caps.
    pub fn push(&mut self, line: &str) {
        let mut end = line.len().min(STDERR_MAX_LINE_BYTES);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let line = &line[..end];
        self.bytes += line.len();
        self.lines.push_back(line.to_owned());
        while self.lines.len() > STDERR_MAX_LINES || self.bytes > STDERR_MAX_BYTES {
            match self.lines.pop_front() {
                Some(old) => self.bytes -= old.len(),
                None => break,
            }
        }
    }

    /// Returns the retained lines, oldest first.
    #[must_use]
    pub fn snapshot(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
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
    child: tokio::sync::Mutex<Option<Child>>,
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

    /// Fails all currently pending requests with an explicit oversized-response
    /// error without permanently closing the transport so framing can recover.
    fn fail_pending_oversized(&self) {
        let senders: Vec<PendingSender> = {
            let mut state = lock(&self.pending);
            state.map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES)));
        }
    }

    /// Waits for the child process to exit (killing it after `SHUTDOWN_GRACE`)
    /// so exited or hung subprocesses are always reaped without leaving zombies.
    async fn reap_child(&self) {
        let mut guard = self.child.lock().await;
        let Some(mut child) = guard.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if tokio::time::timeout(SHUTDOWN_GRACE, child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
        }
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
        if let Ok(mut guard) = self.shared.child.try_lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
                });
            }
        }
    }
}

impl fmt::Debug for StdioTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pending = lock(&self.shared.pending);
        let stderr_lines = lock(&self.shared.stderr).lines.len();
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
        events: mpsc::UnboundedSender<TransportEvent>,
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
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = cmd.spawn().map_err(|e| McpError::Spawn {
            command: command.to_owned(),
            message: e.to_string(),
        })?;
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

        let shared = Arc::new(Shared {
            pending: Mutex::new(PendingState::default()),
            stderr: Mutex::new(StderrRing::default()),
            redactions: collect_secret_redactions(config_env),
            child: tokio::sync::Mutex::new(Some(child)),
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

async fn writer_task(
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

async fn stderr_task(stderr: ChildStderr, shared: Arc<Shared>) {
    let mut reader = BufReader::new(stderr);
    loop {
        match read_line_capped(&mut reader, STDERR_MAX_LINE_BYTES * 4).await {
            Ok(LineRead::Line(bytes)) => {
                let text = String::from_utf8_lossy(&bytes);
                let text = text.trim_end_matches('\r');
                let scrubbed = shared.scrub(text);
                tracing::debug!(target: "shale_mcp::stderr", "{scrubbed}");
                lock(&shared.stderr).push(&scrubbed);
            }
            Ok(LineRead::Oversized(n)) => {
                lock(&shared.stderr).push(&format!("[stderr line of {n} bytes discarded]"));
            }
            Ok(LineRead::Eof) | Err(_) => break,
        }
    }
}

async fn reader_task(
    stdout: ChildStdout,
    shared: Arc<Shared>,
    reply_tx: mpsc::Sender<String>,
    shutdown_tx: watch::Sender<bool>,
    stderr_handle: tokio::task::JoinHandle<()>,
    events: mpsc::UnboundedSender<TransportEvent>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let line = match read_line_capped(&mut reader, MAX_MESSAGE_BYTES).await {
            Ok(LineRead::Line(line)) => line,
            Ok(LineRead::Oversized(n)) => {
                tracing::warn!(
                    bytes = n,
                    limit = MAX_MESSAGE_BYTES,
                    "oversized mcp stdout line exceeded limit"
                );
                shared.fail_pending_oversized();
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
                let preview =
                    shared.scrub(&String::from_utf8_lossy(&trimmed[..trimmed.len().min(120)]));
                tracing::debug!(error = %err, line = %preview, "skipping non-json-rpc stdout line");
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
    let _ = events.send(TransportEvent::Closed(reason));
}

fn dispatch(
    message: Incoming,
    shared: &Arc<Shared>,
    reply_tx: &mpsc::Sender<String>,
    events: &mpsc::UnboundedSender<TransportEvent>,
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
                    let result = outcome.map_err(|e| McpError::Rpc {
                        code: e.code,
                        message: e.message,
                    });
                    let _ = tx.send(result);
                }
                None => tracing::debug!(id = client_id, "response for unknown or abandoned id"),
            }
        }
        Incoming::Request { id, method, .. } => {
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
            let _ = events.send(TransportEvent::Notification { method, params });
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn host(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    #[test]
    fn child_env_drops_secrets_and_keeps_safe_vars() {
        let env = build_child_env(
            host(&[
                ("PATH", "/usr/bin"),
                ("HOME", "/tmp/shale-test-user"),
                ("LANG", "en_US.UTF-8"),
                ("LC_ALL", "C"),
                ("XDG_CONFIG_HOME", "/tmp/shale-test-user/.config"),
                ("OPENAI_API_KEY", "sk-secret"),
                ("ANTHROPIC_API_KEY", "sk-ant"),
                ("GEMINI_API_KEY", "g"),
                ("AWS_SECRET_ACCESS_KEY", "x"),
            ]),
            &BTreeMap::from([("MY_TOKEN".to_owned(), "t".to_owned())]),
        )
        .unwrap();
        let keys: Vec<String> = env
            .keys()
            .map(|k| k.to_string_lossy().into_owned())
            .collect();
        for forbidden in [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(!keys.iter().any(|k| k == forbidden), "{forbidden} leaked");
        }
        for wanted in [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "XDG_CONFIG_HOME",
            "MY_TOKEN",
        ] {
            assert!(keys.iter().any(|k| k == wanted), "{wanted} missing");
        }
        let path = env[OsStr::new("PATH")].to_string_lossy().replace('\\', "/");
        assert!(path.starts_with("/usr/bin"));
        assert!(path.contains("/tmp/shale-test-user/.cargo/bin"));
    }

    #[test]
    fn config_env_overrides_and_validates() {
        let cfg = BTreeMap::from([("PATH".to_owned(), "/custom".to_owned())]);
        let env = build_child_env(host(&[("PATH", "/usr/bin")]), &cfg).unwrap();
        assert_eq!(env[OsStr::new("PATH")], OsString::from("/custom"));
        let bad = BTreeMap::from([("A=B".to_owned(), "x".to_owned())]);
        assert!(build_child_env(host(&[]), &bad).is_err());
    }

    #[test]
    fn stderr_ring_is_bounded() {
        let mut ring = StderrRing::default();
        for i in 0..1000 {
            ring.push(&format!("line {i}"));
        }
        let snap = ring.snapshot();
        assert_eq!(snap.len(), STDERR_MAX_LINES);
        assert_eq!(snap.last().unwrap(), "line 999");

        let mut ring = StderrRing::default();
        for _ in 0..100 {
            ring.push(&"é".repeat(2000));
        }
        let total: usize = ring.snapshot().iter().map(String::len).sum();
        assert!(total <= STDERR_MAX_BYTES);
    }

    #[test]
    fn missing_command_is_actionable() {
        let err = resolve_command("definitely-not-a-real-binary-xyz", OsStr::new("/usr/bin"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("command not found"), "{err}");
    }
}
