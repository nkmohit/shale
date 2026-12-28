//! Per-database single-instance guard and launch-request handoff.
//!
//! One Shale process owns a database at a time. Ownership is an advisory OS
//! lock (`flock` / `LockFileEx`) on `<db>.lock`, not the existence of that file:
//! the kernel releases the lock when its holder exits for any reason, so a lock
//! file left behind by a crash never blocks the next launch. The file is never
//! written to or deleted, because unlinking it would let two processes lock two
//! different inodes under one name.
//!
//! The owner also listens on a private local endpoint (a Unix domain socket or a
//! Windows named pipe). A later launch on the same database, such as a desktop
//! shortcut bound to `shale --quick-ask`, sends its [`LaunchRequest`] there and
//! exits before it opens SQLite, the keychain, or a window. It only exits quietly
//! once the owner confirms that a window was shown. Otherwise it gives up after a
//! fixed time with a message for the user.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use shale_core::{
    MAX_OPEN_FILE_PATH_BYTES, parse_open_url, percent_decode_strict, percent_encode_utf8,
    validate_open_file_path,
};
use shale_providers::updater::SemVer;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// How long a second launch keeps trying to reach or replace the current owner.
///
/// Longer than a normal shutdown, so relaunching while the previous instance is
/// still draining waits for it instead of failing.
pub const DEFAULT_CLAIM_TIMEOUT: Duration = Duration::from_secs(10);

const CLAIM_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Upper bound for one request and its answer, on both sides. Showing a window is
/// part of it.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Shortest time for the last attempt before a timeout, so that a busy computer does not
/// make a healthy instance look dead.
const MIN_EXCHANGE_TIMEOUT: Duration = Duration::from_millis(500);

/// Longest activation token that is passed on. Compositors use less than 100 bytes.
const MAX_ACTIVATION_TOKEN_BYTES: usize = 256;

/// Longest binary version string exchanged during the instance handshake.
const MAX_VERSION_BYTES: usize = 64;

/// Longest encoded target payload allowed in a single IPC line.
const MAX_ENCODED_TARGET_BYTES: usize = MAX_OPEN_FILE_PATH_BYTES * 3;

/// Longest protocol line accepted from a peer.
const MAX_LINE_BYTES: u64 = (MAX_ACTIVATION_TOKEN_BYTES + MAX_ENCODED_TARGET_BYTES + 64) as u64;

/// Binary and schema versions exchanged before forwarding a launch to a live owner.
///
/// A newer launch asks an older live instance to quit cleanly so the newer build
/// can claim the database lock before running any pending schema migrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceVersion {
    pub app_version: String,
    pub schema_version: i64,
}

impl InstanceVersion {
    /// Returns the version of this build and its latest supported schema version.
    #[must_use]
    pub fn current() -> Self {
        Self {
            app_version: crate::cli::APP_VERSION.to_owned(),
            schema_version: shale_store::migrations::latest_version(),
        }
    }

    /// Orders two versions by SemVer first and schema version second.
    ///
    /// Returns `None` if either `app_version` cannot be parsed as SemVer.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        let lhs = SemVer::parse_tag(&self.app_version).ok()?;
        let rhs = SemVer::parse_tag(&other.app_version).ok()?;
        Some(
            lhs.cmp(&rhs)
                .then_with(|| self.schema_version.cmp(&other.schema_version)),
        )
    }

    /// Returns `true` when `self` is strictly newer than `other`.
    #[must_use]
    pub fn is_newer_than(&self, other: &Self) -> bool {
        self.compare(other) == Some(Ordering::Greater)
    }

    fn is_wire_safe(&self) -> bool {
        (1..=MAX_VERSION_BYTES).contains(&self.app_version.len())
            && self.app_version.bytes().all(|byte| byte.is_ascii_graphic())
            && self.schema_version >= 0
    }

    fn to_wire_pair(&self) -> String {
        format!("{} {}", self.app_version, self.schema_version)
    }

    fn from_wire_pair(raw: &str) -> Option<Self> {
        let (app_version, schema_str) = raw.split_once(' ')?;
        if schema_str.is_empty() || !schema_str.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let schema_version = schema_str.parse::<i64>().ok()?;
        let version = Self {
            app_version: app_version.to_owned(),
            schema_version,
        };
        version.is_wire_safe().then_some(version)
    }

    fn to_version_reply(&self) -> String {
        format!("version {}\n", self.to_wire_pair())
    }

    fn from_version_reply(line: &str) -> Option<Self> {
        line.strip_prefix("version ")?
            .strip_suffix('\n')
            .and_then(Self::from_wire_pair)
    }
}

/// A Wayland `xdg_activation_v1` token: the permission that the compositor gave a
/// launched process to put one window in front.
#[derive(Clone, PartialEq, Eq)]
pub struct ActivationToken(String);

impl ActivationToken {
    /// Returns `None` for text that cannot be sent as one short protocol word.
    #[must_use]
    pub fn new(token: &str) -> Option<Self> {
        let is_valid = (1..=MAX_ACTIVATION_TOKEN_BYTES).contains(&token.len())
            && token.bytes().all(|byte| byte.is_ascii_graphic());
        is_valid.then(|| Self(token.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ActivationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ActivationToken(..)")
    }
}

/// The action that a launch asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind {
    /// Open another workspace window (plain `shale`).
    OpenWindow,
    /// Show Quick Ask (`shale --quick-ask`).
    QuickAsk,
    /// Route a validated `shale://` or `file://` URL to a running workspace window.
    OpenUrl,
    /// Route a validated local `.json`/`.md`/`.markdown`/`.jsonl` file for import confirmation.
    ImportFile,
}

/// What a second launch asks the running instance to do.
#[derive(Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    pub kind: LaunchKind,
    /// Lets the running instance take the focus that was meant for this process.
    pub activation_token: Option<ActivationToken>,
    /// Validated URL or absolute file path for [`LaunchKind::OpenUrl`] / [`LaunchKind::ImportFile`].
    pub target: Option<String>,
}

impl fmt::Debug for LaunchRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let target_debug = match (&self.kind, &self.target) {
            (LaunchKind::OpenUrl, Some(_)) => Some("[REDACTED]"),
            (_, Some(value)) => Some(value.as_str()),
            (_, None) => None,
        };
        f.debug_struct("LaunchRequest")
            .field("kind", &self.kind)
            .field("activation_token", &self.activation_token)
            .field("target", &target_debug)
            .finish()
    }
}

impl LaunchRequest {
    #[must_use]
    pub const fn new(kind: LaunchKind) -> Self {
        Self {
            kind,
            activation_token: None,
            target: None,
        }
    }

    /// Creates an [`LaunchKind::OpenUrl`] launch request carrying `url`.
    #[must_use]
    pub fn open_url(url: String, activation_token: Option<ActivationToken>) -> Self {
        Self {
            kind: LaunchKind::OpenUrl,
            activation_token,
            target: Some(url),
        }
    }

    /// Creates an [`LaunchKind::ImportFile`] launch request carrying an absolute file `path`.
    #[must_use]
    pub fn import_file(path: String, activation_token: Option<ActivationToken>) -> Self {
        Self {
            kind: LaunchKind::ImportFile,
            activation_token,
            target: Some(path),
        }
    }

    /// Reads the Wayland activation token from the process environment, if present and valid.
    #[must_use]
    pub fn activation_token_from_environment() -> Option<ActivationToken> {
        if cfg!(target_os = "linux") {
            std::env::var("XDG_ACTIVATION_TOKEN")
                .ok()
                .and_then(|token| ActivationToken::new(&token))
        } else {
            None
        }
    }

    /// The request of this process, with the activation token it was started with.
    #[must_use]
    pub fn from_environment(quick_ask: bool) -> Self {
        let kind = if quick_ask {
            LaunchKind::QuickAsk
        } else {
            LaunchKind::OpenWindow
        };
        Self {
            kind,
            activation_token: Self::activation_token_from_environment(),
            target: None,
        }
    }

    fn to_line(&self) -> Option<String> {
        let line = match self.kind {
            LaunchKind::OpenWindow | LaunchKind::QuickAsk => {
                if self.target.is_some() {
                    return None;
                }
                let kind = match self.kind {
                    LaunchKind::OpenWindow => "open-window",
                    LaunchKind::QuickAsk => "quick-ask",
                    LaunchKind::OpenUrl | LaunchKind::ImportFile => return None,
                };
                match &self.activation_token {
                    Some(token) => format!("{kind} {}\n", token.as_str()),
                    None => format!("{kind}\n"),
                }
            }
            LaunchKind::OpenUrl => {
                let url = self.target.as_deref()?;
                parse_open_url(url).ok()?;
                let token = self
                    .activation_token
                    .as_ref()
                    .map_or("-", ActivationToken::as_str);
                format!("open-url {token} {url}\n")
            }
            LaunchKind::ImportFile => {
                let path = self.target.as_deref()?;
                validate_open_file_path(path).ok()?;
                let token = self
                    .activation_token
                    .as_ref()
                    .map_or("-", ActivationToken::as_str);
                let encoded = percent_encode_utf8(path);
                format!("import-file {token} {encoded}\n")
            }
        };
        (line.len() as u64 <= MAX_LINE_BYTES).then_some(line)
    }

    fn from_line(line: &str) -> Option<Self> {
        let line = line.strip_suffix('\n')?;
        if let Some(rest) = line.strip_prefix("open-url ") {
            let (token_word, url) = rest.split_once(' ')?;
            if url.contains(' ') {
                return None;
            }
            let activation_token = parse_optional_token(token_word)?;
            parse_open_url(url).ok()?;
            return Some(Self::open_url(url.to_owned(), activation_token));
        }
        if let Some(rest) = line.strip_prefix("import-file ") {
            let (token_word, encoded) = rest.split_once(' ')?;
            if encoded.contains(' ') {
                return None;
            }
            let activation_token = parse_optional_token(token_word)?;
            let decoded = percent_decode_strict(encoded, false, false).ok()?;
            let path = validate_open_file_path(&decoded).ok()?;
            return Some(Self::import_file(path, activation_token));
        }
        let (kind, token) = match line.split_once(' ') {
            Some((kind, token)) => (kind, Some(ActivationToken::new(token)?)),
            None => (line, None),
        };
        let kind = match kind {
            "open-window" => LaunchKind::OpenWindow,
            "quick-ask" => LaunchKind::QuickAsk,
            _ => return None,
        };
        Some(Self {
            kind,
            activation_token: token,
            target: None,
        })
    }
}

/// Wire message sent by a launching Shale process to the current owner.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerMessage {
    /// Asks the owner for its binary and schema versions.
    VersionQuery,
    /// Asks an older owner to shut down cleanly so a newer launch can take over.
    Replace(InstanceVersion),
    /// Forwards a window, Quick Ask, URL, or file launch to a compatible owner.
    Launch(LaunchRequest),
}

impl PeerMessage {
    fn from_line(line: &str) -> Option<Self> {
        if line == "version\n" {
            return Some(Self::VersionQuery);
        }
        if let Some(rest) = line
            .strip_prefix("replace ")
            .and_then(|s| s.strip_suffix('\n'))
        {
            return InstanceVersion::from_wire_pair(rest).map(Self::Replace);
        }
        LaunchRequest::from_line(line).map(Self::Launch)
    }
}

fn parse_optional_token(word: &str) -> Option<Option<ActivationToken>> {
    if word == "-" {
        Some(None)
    } else {
        ActivationToken::new(word).map(Some)
    }
}

/// What the running instance answers to a [`LaunchRequest`] or replace request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    /// A window was shown.
    Shown,
    /// The database is still being opened or recovered.
    Starting,
    /// The user has to answer the question about a damaged database first.
    AskingUser,
    /// The older owner accepted a replace request and is shutting down cleanly.
    Quitting,
    /// The owner refused to quit because the requester is not strictly newer.
    Declined,
}

impl Reply {
    const ALL: [Self; 5] = [
        Self::Shown,
        Self::Starting,
        Self::AskingUser,
        Self::Quitting,
        Self::Declined,
    ];

    const fn as_line(self) -> &'static str {
        match self {
            Self::Shown => "shown\n",
            Self::Starting => "starting\n",
            Self::AskingUser => "asking-user\n",
            Self::Quitting => "quitting\n",
            Self::Declined => "declined\n",
        }
    }

    fn from_line(line: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reply| reply.as_line() == line)
    }
}

/// Exclusive ownership of one database, held until the last clone of the
/// surrounding [`Arc`] is dropped or the process ends.
#[derive(Debug)]
pub struct InstanceLock {
    db_path: PathBuf,
    /// Keeps the OS lock alive; closing the handle releases it.
    _file: File,
}

impl InstanceLock {
    /// Tries to become the owner of `db_path` without blocking.
    ///
    /// Returns `Ok(None)` when another live holder owns it, and an error when
    /// locking is not possible at all (for example an unwritable directory or a
    /// filesystem without lock support).
    pub fn try_acquire(db_path: &Path) -> io::Result<Option<Self>> {
        create_missing_parent(db_path)?;
        let lock_path = sibling_path(db_path, ".lock");
        // Opening a FIFO would block and a symlink could point anywhere, so only
        // a missing or regular file is acceptable.
        match std::fs::symlink_metadata(&lock_path) {
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("lock path is not a regular file: {}", lock_path.display()),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        #[cfg(windows)]
        let file = shale_store::windows_acl::open_or_create_private_file(&lock_path, true)?;
        #[cfg(not(windows))]
        let file = {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            options.open(&lock_path)?
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                db_path: db_path.to_path_buf(),
                _file: file,
            })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

/// A request from a later launch, waiting for the UI to show a window.
///
/// Dropping it tells that process that nothing was shown.
#[derive(Debug)]
pub struct ForwardedLaunch {
    request: LaunchRequest,
    shown: oneshot::Sender<()>,
}

impl ForwardedLaunch {
    /// Also returns the receiver that resolves once a window is shown, or fails if
    /// the launch is dropped.
    #[must_use]
    pub fn new(request: LaunchRequest) -> (Self, oneshot::Receiver<()>) {
        let (shown, shown_rx) = oneshot::channel();
        (Self { request, shown }, shown_rx)
    }

    #[must_use]
    pub const fn request(&self) -> &LaunchRequest {
        &self.request
    }

    /// Whether the other process has given up, for example because this one was busy
    /// for too long. It has told the user so, and a late window would be a surprise.
    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.shown.is_closed()
    }

    /// Lets the other process exit, because its window is visible.
    pub fn confirm_shown(self) {
        let _ = self.shown.send(());
    }
}

/// How launches are answered at the moment.
#[derive(Clone)]
enum Phase {
    Starting,
    AskingUser,
    Running {
        launches: mpsc::Sender<ForwardedLaunch>,
        ui_stop: CancellationToken,
    },
}

/// This process as the owner of a database: the lock, and the listener that answers
/// later launches from the first moment on. Dropping it gives up both.
///
/// The listener has its own small thread, because it has to answer before the engine
/// runtime exists and while the UI thread is busy.
#[derive(Debug)]
pub struct RunningInstance {
    lock: Option<Arc<InstanceLock>>,
    version: InstanceVersion,
    quit_requested: CancellationToken,
    phase: watch::Sender<Phase>,
    stop: CancellationToken,
    listener: Option<JoinHandle<()>>,
}

impl fmt::Debug for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Starting => "Starting",
            Self::AskingUser => "AskingUser",
            Self::Running { .. } => "Running",
        })
    }
}

impl RunningInstance {
    fn with_version(lock: Option<InstanceLock>, version: InstanceVersion) -> Self {
        let lock = lock.map(Arc::new);
        let quit_requested = CancellationToken::new();
        let (phase, phase_rx) = watch::channel(Phase::Starting);
        let stop = CancellationToken::new();
        let listener = lock.clone().and_then(|lock| {
            let stop = stop.clone();
            let version = version.clone();
            let quit_requested = quit_requested.clone();
            std::thread::Builder::new()
                .name("shale-launches".to_owned())
                .spawn(move || run_listener(&lock, version, quit_requested, phase_rx, &stop))
                .map_err(|err| tracing::warn!(error = %err, "cannot listen for later launches"))
                .ok()
        });
        Self {
            lock,
            version,
            quit_requested,
            phase,
            stop,
            listener,
        }
    }

    /// The binary and schema versions advertised by this running instance.
    #[must_use]
    pub const fn version(&self) -> &InstanceVersion {
        &self.version
    }

    /// Token cancelled when a strictly newer Shale launch asks this instance to quit cleanly.
    #[must_use]
    pub fn quit_requested(&self) -> CancellationToken {
        self.quit_requested.clone()
    }

    /// The database lock. `None` for in-memory databases and when the filesystem
    /// cannot provide locks.
    #[must_use]
    pub fn lock(&self) -> Option<Arc<InstanceLock>> {
        self.lock.clone()
    }

    /// Tells later launches to wait, because no window can be shown yet.
    pub fn set_starting(&self) {
        self.phase.send_replace(Phase::Starting);
    }

    /// Sends later launches to the question about a damaged database.
    pub fn set_asking_user(&self) {
        self.phase.send_replace(Phase::AskingUser);
    }

    /// Hands later launches to the UI until `ui_stop` is cancelled. From then on they
    /// get no answer and wait for the lock instead.
    pub fn serve(&self, launches: mpsc::Sender<ForwardedLaunch>, ui_stop: CancellationToken) {
        self.phase
            .send_replace(Phase::Running { launches, ui_stop });
    }
}

impl Drop for RunningInstance {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(listener) = self.listener.take() {
            // Nothing in that thread blocks. Waiting for it makes sure that the
            // endpoint and the lock are gone when this returns.
            let _ = listener.join();
        }
    }
}

/// Outcome of [`claim_or_forward`].
#[derive(Debug)]
pub enum LaunchClaim {
    /// This process should start.
    Primary(RunningInstance),
    /// The running instance has shown a window; this process should exit.
    Forwarded,
}

/// Claims `db_path` for this process, or hands `request` to the live owner.
///
/// Both are retried until `timeout`, which covers an owner that is still
/// starting, shutting down, or quitting for an upgrade. Failing to create or
/// lock the lock file never prevents startup.
///
/// # Errors
///
/// Fails with a message for the user when a live process keeps the lock and
/// cannot be replaced or does not show a window.
pub fn claim_or_forward(
    db_path: &Path,
    request: &LaunchRequest,
    timeout: Duration,
) -> anyhow::Result<LaunchClaim> {
    claim_or_forward_with_version(db_path, request, &InstanceVersion::current(), timeout)
}

/// Like [`claim_or_forward`], advertising and comparing `client_version`.
///
/// If a live owner reports an older version, this asks it to quit cleanly and
/// waits for it to release `<db>.lock` before returning [`LaunchClaim::Primary`].
///
/// # Errors
///
/// Fails with a message for the user when a live process keeps the lock and
/// cannot be replaced or does not show a window.
pub fn claim_or_forward_with_version(
    db_path: &Path,
    request: &LaunchRequest,
    client_version: &InstanceVersion,
    timeout: Duration,
) -> anyhow::Result<LaunchClaim> {
    if is_in_memory(db_path) {
        return Ok(LaunchClaim::Primary(RunningInstance::with_version(
            None,
            client_version.clone(),
        )));
    }
    let deadline = Instant::now() + timeout;
    loop {
        match InstanceLock::try_acquire(db_path) {
            Ok(Some(lock)) => {
                return Ok(LaunchClaim::Primary(RunningInstance::with_version(
                    Some(lock),
                    client_version.clone(),
                )));
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %err,
                    "cannot lock the database for a single instance; starting without the guard"
                );
                return Ok(LaunchClaim::Primary(RunningInstance::with_version(
                    None,
                    client_version.clone(),
                )));
            }
        }
        match forward_request(db_path, request, client_version, deadline) {
            Attempt::Answered(Reply::Shown) => return Ok(LaunchClaim::Forwarded),
            unsuccessful => wait_for_retry(db_path, &unsuccessful, deadline)?,
        }
    }
}

/// Hands `request` to a Shale that already listens for `db_path`, and returns whether
/// it has shown a window. Creates and locks nothing, so a shortcut that is pressed
/// often stays cheap. `false` means that [`claim_or_forward`] has to decide.
///
/// # Errors
///
/// Fails with a message for the user when that process does not show a window within
/// `timeout`.
pub fn forward_to_running(
    db_path: &Path,
    request: &LaunchRequest,
    timeout: Duration,
) -> anyhow::Result<bool> {
    forward_to_running_with_version(db_path, request, &InstanceVersion::current(), timeout)
}

/// Like [`forward_to_running`], advertising and comparing `client_version`.
///
/// When the running owner is older and accepts the replace request, returns
/// `Ok(false)` immediately so the caller proceeds into [`claim_or_forward_with_version`]
/// and waits for the lock to be released.
///
/// # Errors
///
/// Fails with a message for the user when a compatible owner does not show a
/// window within `timeout`, or versions cannot be compared.
pub fn forward_to_running_with_version(
    db_path: &Path,
    request: &LaunchRequest,
    client_version: &InstanceVersion,
    timeout: Duration,
) -> anyhow::Result<bool> {
    if is_in_memory(db_path) {
        return Ok(false);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match forward_request(db_path, request, client_version, deadline) {
            Attempt::Answered(Reply::Shown) => return Ok(true),
            Attempt::NotListening(_) | Attempt::UnsupportedProtocol | Attempt::Replacing => {
                return Ok(false);
            }
            unsuccessful => wait_for_retry(db_path, &unsuccessful, deadline)?,
        }
    }
}

fn is_in_memory(db_path: &Path) -> bool {
    db_path.as_os_str() == ":memory:"
}

/// Result of offering a request to the owner once.
#[derive(Debug)]
enum Attempt {
    Answered(Reply),
    /// The older owner accepted a replace request and is shutting down.
    Replacing,
    /// The owner closed the version query without a version reply (older build or closing).
    UnsupportedProtocol,
    /// Either version string could not be parsed as SemVer.
    IncompatibleVersion(InstanceVersion),
    /// There is an owner, but it did not answer in time.
    NoAnswer,
    /// Nobody listens, or the listener hung up because it is closing.
    NotListening(io::Error),
}

/// Pauses before the next attempt, or fails with the message for the user.
fn wait_for_retry(db_path: &Path, attempt: &Attempt, deadline: Instant) -> anyhow::Result<()> {
    let path = db_path.display();
    if matches!(attempt, Attempt::Answered(Reply::AskingUser)) {
        anyhow::bail!(
            "Shale is already running and is waiting for your answer about the damaged database at `{path}`. Switch to that window to continue"
        );
    }
    if let Attempt::IncompatibleVersion(owner) = attempt {
        anyhow::bail!(
            "Shale v{} (schema v{}) is already running with the database at `{path}`, and its version cannot be compared with this build. Quit that instance first, or launch with `--db <other-path>`",
            owner.app_version,
            owner.schema_version
        );
    }
    if matches!(attempt, Attempt::Answered(Reply::Declined)) {
        anyhow::bail!(
            "Shale is already running with the database at `{path}` and declined to quit for this launch. Quit that instance first, or launch with `--db <other-path>`"
        );
    }
    if Instant::now() < deadline {
        std::thread::sleep(CLAIM_RETRY_INTERVAL);
        return Ok(());
    }
    if matches!(attempt, Attempt::Replacing) {
        anyhow::bail!(
            "An older Shale instance is still shutting down for the database at `{path}`. Try launching again in a moment, or quit that instance first"
        );
    }
    if matches!(attempt, Attempt::UnsupportedProtocol) {
        anyhow::bail!(
            "Another Shale instance (possibly an older version) is already running with the database at `{path}` and did not respond to the version check. Quit that instance first, or launch with `--db <other-path>`"
        );
    }
    if matches!(attempt, Attempt::Answered(Reply::Starting)) {
        anyhow::bail!(
            "Another Shale is still opening or recovering the database at `{path}`. Recovering a large database can take minutes. Wait until its window appears, or launch with `--db <other-path>`"
        );
    }
    let reason = match attempt {
        Attempt::NotListening(err) => err.to_string(),
        _ => "no answer in time".to_owned(),
    };
    anyhow::bail!(
        "Shale is already running with the database at `{path}` but did not respond ({reason}). If it is closing, try again in a moment. Otherwise quit that instance first, or launch with `--db <other-path>`"
    )
}

/// Queries the owner's version, then either asks an older owner to quit or
/// forwards `request` to a same-version / newer owner.
fn forward_request(
    db_path: &Path,
    request: &LaunchRequest,
    client_version: &InstanceVersion,
    deadline: Instant,
) -> Attempt {
    let limit = deadline
        .saturating_duration_since(Instant::now())
        .clamp(MIN_EXCHANGE_TIMEOUT, EXCHANGE_TIMEOUT);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return Attempt::NotListening(err),
    };
    let Some(line) = request.to_line() else {
        return Attempt::NotListening(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid launch request",
        ));
    };
    let exchange = async {
        let version_line = match send_and_read_line(db_path, "version\n").await {
            Ok(line) => line,
            Err(err) => return Attempt::NotListening(err),
        };
        let Some(owner_version) = InstanceVersion::from_version_reply(&version_line) else {
            return Attempt::UnsupportedProtocol;
        };
        let Some(order) = client_version.compare(&owner_version) else {
            return Attempt::IncompatibleVersion(owner_version);
        };
        if order == Ordering::Greater {
            let replace_line = format!("replace {}\n", client_version.to_wire_pair());
            let reply_line = match send_and_read_line(db_path, &replace_line).await {
                Ok(line) => line,
                Err(err) => return Attempt::NotListening(err),
            };
            return match Reply::from_line(&reply_line) {
                Some(Reply::Quitting) => Attempt::Replacing,
                Some(reply) => Attempt::Answered(reply),
                None => Attempt::NotListening(io::Error::other("the replace request was refused")),
            };
        }
        let reply_line = match send_and_read_line(db_path, &line).await {
            Ok(line) => line,
            Err(err) => return Attempt::NotListening(err),
        };
        match Reply::from_line(&reply_line) {
            Some(reply) => Attempt::Answered(reply),
            None => Attempt::NotListening(io::Error::other("the request was not accepted")),
        }
    };
    match runtime.block_on(async { tokio::time::timeout(limit, exchange).await }) {
        Ok(attempt) => attempt,
        Err(_) => Attempt::NoAnswer,
    }
}

async fn send_and_read_line(db_path: &Path, line: &str) -> io::Result<String> {
    let mut stream = endpoint::connect(db_path).await?;
    stream.write_all(line.as_bytes()).await?;
    stream.flush().await?;
    read_line(&mut stream).await
}

/// Body of the listener thread. Returns when `stop` or the UI's stop token is cancelled.
fn run_listener(
    lock: &InstanceLock,
    version: InstanceVersion,
    quit_requested: CancellationToken,
    phase: watch::Receiver<Phase>,
    stop: &CancellationToken,
) {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        // Leaving the runtime ends exchanges that are still open, so those clients
        // see at once that this instance is closing.
        Ok(runtime) => {
            runtime.block_on(answer_launches(lock, version, quit_requested, phase, stop))
        }
        Err(err) => tracing::warn!(error = %err, "cannot listen for later launches"),
    }
}

/// Answers launch requests for the database owned by `lock`.
///
/// Holding `lock` for the whole call guarantees that any endpoint found at bind
/// time is stale, and that this one is removed before a successor can bind.
async fn answer_launches(
    lock: &InstanceLock,
    version: InstanceVersion,
    quit_requested: CancellationToken,
    mut phase: watch::Receiver<Phase>,
    stop: &CancellationToken,
) {
    let mut listener = match endpoint::Listener::bind(&lock.db_path) {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "cannot listen for launch requests; later launches cannot reach this window"
            );
            return;
        }
    };
    loop {
        let accepted = tokio::select! {
            biased;
            () = stop.cancelled() => break,
            () = ui_stopped(&mut phase) => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok(stream) => {
                let phase = phase.borrow().clone();
                let version = version.clone();
                let quit_requested = quit_requested.clone();
                // A silent client must not hold up the next launch.
                tokio::spawn(async move {
                    let exchange = answer_request(stream, phase, version, quit_requested);
                    match tokio::time::timeout(EXCHANGE_TIMEOUT, exchange).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            tracing::debug!(error = %err, "launch request failed");
                        }
                        Err(_) => tracing::debug!("launch request timed out"),
                    }
                });
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to accept a launch request");
                // Do not spin if the error persists (for example no free descriptors).
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Resolves once a UI has been attached and has stopped.
async fn ui_stopped(phase: &mut watch::Receiver<Phase>) {
    loop {
        let ui_stop = match &*phase.borrow_and_update() {
            Phase::Running { ui_stop, .. } => Some(ui_stop.clone()),
            Phase::Starting | Phase::AskingUser => None,
        };
        if let Some(ui_stop) = ui_stop {
            ui_stop.cancelled().await;
            return;
        }
        if phase.changed().await.is_err() {
            // The owner is being dropped, which also cancels its stop token.
            return;
        }
    }
}

async fn answer_request<S>(
    mut stream: S,
    phase: Phase,
    owner_version: InstanceVersion,
    quit_requested: CancellationToken,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let message = PeerMessage::from_line(&read_line(&mut stream).await?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown launch request"))?;
    let reply_line = match message {
        PeerMessage::VersionQuery => owner_version.to_version_reply(),
        PeerMessage::Replace(requester) => {
            let reply = match phase {
                Phase::Starting => Reply::Starting,
                Phase::AskingUser => Reply::AskingUser,
                Phase::Running { .. } => {
                    if requester.is_newer_than(&owner_version) {
                        quit_requested.cancel();
                        Reply::Quitting
                    } else {
                        Reply::Declined
                    }
                }
            };
            reply.as_line().to_owned()
        }
        PeerMessage::Launch(request) => {
            let reply = match phase {
                Phase::Starting => Reply::Starting,
                Phase::AskingUser => Reply::AskingUser,
                Phase::Running { launches, .. } => {
                    let (launch, shown_rx) = ForwardedLaunch::new(request);
                    launches
                        .try_send(launch)
                        .map_err(|_| io::Error::other("the window loop is busy or has stopped"))?;
                    // Only the UI can tell that a window is visible, so a UI that hangs leaves
                    // the client without a reply. A client that gives up ends the wait.
                    let mut unexpected = [0u8; 1];
                    tokio::select! {
                        shown = shown_rx => {
                            shown.map_err(|_| io::Error::other("no window could be shown"))?;
                        }
                        _ = stream.read(&mut unexpected) => {
                            return Err(io::ErrorKind::ConnectionAborted.into());
                        }
                    }
                    Reply::Shown
                }
            };
            reply.as_line().to_owned()
        }
    };
    stream.write_all(reply_line.as_bytes()).await?;
    stream.flush().await?;
    // Let the client hang up first: closing a named pipe can discard unread data.
    let _ = stream.read(&mut [0u8; 1]).await;
    Ok(())
}

async fn read_line<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<String> {
    let mut line = String::new();
    BufReader::new(stream.take(MAX_LINE_BYTES))
        .read_line(&mut line)
        .await?;
    Ok(line)
}

fn sibling_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut path = OsString::from(db_path.as_os_str());
    path.push(suffix);
    PathBuf::from(path)
}

/// Creates the database directory on first launch, private like `Store::open` does.
fn create_missing_parent(db_path: &Path) -> io::Result<()> {
    let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        shale_store::windows_acl::create_private_dir_all(parent)
    }
    #[cfg(not(windows))]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(parent)
    }
}

#[cfg(unix)]
mod endpoint {
    use std::io;
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};

    use super::sibling_path;

    /// Name derived from the resolved lock path, so relative and absolute spellings
    /// of one database agree across processes. FNV-1a is stable between builds,
    /// unlike the standard library's hasher.
    fn fallback_name(db_path: &Path) -> io::Result<String> {
        let resolved = std::fs::canonicalize(sibling_path(db_path, ".lock"))?;
        let hash = resolved
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        Ok(format!("shale-{hash:016x}.sock"))
    }

    /// Socket locations in order of preference. The database directory is
    /// private, but its path can exceed the short `sockaddr_un` limit or its
    /// filesystem may not support sockets, so a per-user runtime (or temporary)
    /// directory is the fallback.
    fn candidates(db_path: &Path) -> io::Result<[PathBuf; 2]> {
        let fallback_dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
        Ok([
            sibling_path(db_path, ".sock"),
            fallback_dir.join(fallback_name(db_path)?),
        ])
    }

    unsafe extern "C" {
        safe fn geteuid() -> u32;
    }

    /// Fails unless the other end of `stream` belongs to the current user.
    ///
    /// The fallback directory can be shared (`/tmp`), where another user could take the
    /// name first and swallow launches. File modes alone also differ between systems.
    fn require_same_user(stream: &UnixStream) -> io::Result<()> {
        if stream.peer_cred()?.uid() == geteuid() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the launch socket belongs to another user",
            ))
        }
    }

    async fn connect_to(path: PathBuf) -> io::Result<UnixStream> {
        let stream = UnixStream::connect(path).await?;
        require_same_user(&stream)?;
        Ok(stream)
    }

    pub(super) async fn connect(db_path: &Path) -> io::Result<UnixStream> {
        let [preferred, fallback] = candidates(db_path)?;
        match connect_to(preferred).await {
            Ok(stream) => Ok(stream),
            Err(_) => connect_to(fallback).await,
        }
    }

    pub(super) struct Listener {
        listener: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        pub(super) fn bind(db_path: &Path) -> io::Result<Self> {
            let [preferred, fallback] = candidates(db_path)?;
            Self::bind_at(preferred).or_else(|err| {
                tracing::debug!(error = %err, "using the fallback launch socket location");
                Self::bind_at(fallback)
            })
        }

        fn bind_at(path: PathBuf) -> io::Result<Self> {
            // A crash leaves the socket file behind and bind(2) refuses to reuse
            // it. The caller owns the instance lock, so nobody is listening.
            // Anything that is not a socket belongs to the user: leave it alone.
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_socket()) {
                std::fs::remove_file(&path)?;
            }
            let bound = Self {
                listener: UnixListener::bind(&path)?,
                path,
            };
            std::fs::set_permissions(&bound.path, std::fs::Permissions::from_mode(0o600))?;
            Ok(bound)
        }

        pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
            loop {
                let (stream, _) = self.listener.accept().await?;
                match require_same_user(&stream) {
                    Ok(()) => return Ok(stream),
                    Err(err) => tracing::debug!(error = %err, "refused a launch request"),
                }
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(windows)]
mod endpoint {
    use std::ffi::c_void;
    use std::io::{self, Read as _};
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Path, PathBuf};

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use uuid::Uuid;

    use super::sibling_path;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetNamedPipeServerProcessId(pipe: *mut c_void, process_id: *mut u32) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }

    fn pipe_name(id: Uuid) -> String {
        format!(r"\\.\pipe\shale-{}", id.simple())
    }

    /// Reads the pipe that the owner has announced next to the database.
    ///
    /// Pipe names are visible to all users, so with a name that can be guessed another
    /// user could answer launches. Only someone who can write to the database folder can
    /// announce one.
    fn announced_pipe(db_path: &Path) -> io::Result<String> {
        let mut text = String::new();
        std::fs::File::open(sibling_path(db_path, ".pipe"))?
            .take(64)
            .read_to_string(&mut text)?;
        let id = Uuid::try_parse(&text)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(pipe_name(id))
    }

    pub(super) async fn connect(db_path: &Path) -> io::Result<NamedPipeClient> {
        let client = ClientOptions::new().open(announced_pipe(db_path)?)?;
        let mut process_id = 0;
        // Windows lets only the process that the user has just started come to the front.
        // This passes that right on. If it fails, the taskbar button flashes instead.
        // SAFETY: the handle is an open pipe and `process_id` outlives the call.
        unsafe {
            if GetNamedPipeServerProcessId(client.as_raw_handle(), &raw mut process_id) != 0 {
                AllowSetForegroundWindow(process_id);
            }
        }
        Ok(client)
    }

    /// Named pipes vanish with their owner, so only the announcement can be stale.
    /// The default security descriptor only lets the owning user write, and Tokio
    /// refuses clients from other computers.
    pub(super) struct Listener {
        name: String,
        announcement: PathBuf,
        pending: NamedPipeServer,
    }

    impl Listener {
        pub(super) fn bind(db_path: &Path) -> io::Result<Self> {
            use std::io::Write as _;

            let id = Uuid::new_v4();
            let name = pipe_name(id);
            let pending = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)?;
            let announcement = sibling_path(db_path, ".pipe");
            let mut file =
                shale_store::windows_acl::open_or_create_private_file(&announcement, false)?;
            file.set_len(0)?;
            file.write_all(id.simple().to_string().as_bytes())?;
            file.flush()?;
            Ok(Self {
                name,
                announcement,
                pending,
            })
        }

        pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            let connected = self.pending.connect().await;
            // Each instance serves one client. Replace it even after a failed
            // connect, otherwise the broken instance would be polled forever.
            let next = ServerOptions::new().create(&self.name)?;
            let current = std::mem::replace(&mut self.pending, next);
            connected.map(|()| current)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.announcement);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_short_requests_are_accepted() {
        let token = ActivationToken::new("sway-1234_TIME5678").expect("valid token");
        for request in [
            LaunchRequest::new(LaunchKind::OpenWindow),
            LaunchRequest::new(LaunchKind::QuickAsk),
            LaunchRequest {
                kind: LaunchKind::QuickAsk,
                activation_token: Some(token.clone()),
                target: None,
            },
            LaunchRequest::open_url("shale://open".to_owned(), Some(token.clone())),
            LaunchRequest::open_url(
                "shale://mcp/install?name=Test&url=https%3A%2F%2Fmcp.example.com%2Fmcp".to_owned(),
                None,
            ),
            LaunchRequest::import_file(
                "/home/alice/My Exports/chat #1.json".to_owned(),
                Some(token),
            ),
        ] {
            let line = request.to_line().expect("valid request serializes");
            assert_eq!(LaunchRequest::from_line(&line), Some(request));
        }
        let long = "x".repeat(MAX_ACTIVATION_TOKEN_BYTES + 1);
        for line in [
            "",
            "quick-ask",
            "quit\n",
            "quick-ask \n",
            "quick-ask two words\n",
            "quick-ask\r\n",
            "open-url - http://evil.example\n",
            "open-url - shale://unknown\n",
            "open-url - shale://open extra\n",
            "open-url bad token shale://open\n",
            "import-file - %2Ftmp%2F..%2Fsecret.json\n",
            "import-file - relative.json\n",
            "import-file - %2Ftmp%2Fscript.sh\n",
            "import-file - %ZZ\n",
            &format!("quick-ask {long}\n"),
        ] {
            assert_eq!(LaunchRequest::from_line(line), None, "{line:?}");
        }
        let longest = LaunchRequest {
            kind: LaunchKind::OpenWindow,
            activation_token: ActivationToken::new(&long[1..]),
            target: None,
        };
        assert!(longest.activation_token.is_some());
        assert!(longest.to_line().expect("longest").len() as u64 <= MAX_LINE_BYTES);
    }

    #[test]
    fn activation_token_and_open_url_target_are_not_printed() {
        let token = ActivationToken::new("secret").expect("valid token");
        assert!(!format!("{token:?}").contains("secret"));
        let url_req = LaunchRequest::open_url(
            "shale://mcp/install?name=Srv&config=eyJrZXkiOiJzdXBlci1zZWNyZXQifQ".to_owned(),
            Some(token),
        );
        let dbg = format!("{url_req:?}");
        assert!(!dbg.contains("super-secret"));
        assert!(!dbg.contains("eyJrZXki"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn version_comparison_and_peer_messages() {
        let v = |app: &str, schema: i64| InstanceVersion {
            app_version: app.to_owned(),
            schema_version: schema,
        };
        assert!(v("0.2.0", 25).is_newer_than(&v("0.1.0", 25)));
        assert!(v("0.1.0", 26).is_newer_than(&v("0.1.0", 25)));
        assert!(v("0.1.0", 25).is_newer_than(&v("0.1.0-rc.1", 25)));
        assert!(!v("0.1.0", 25).is_newer_than(&v("0.1.0", 25)));
        assert!(!v("0.1.0", 25).is_newer_than(&v("0.2.0", 25)));
        assert_eq!(v("dev", 1).compare(&v("0.1.0", 1)), None);

        assert_eq!(
            PeerMessage::from_line("version\n"),
            Some(PeerMessage::VersionQuery)
        );
        assert_eq!(
            PeerMessage::from_line("replace 0.2.0 26\n"),
            Some(PeerMessage::Replace(v("0.2.0", 26)))
        );
        for invalid in [
            "quit\n",
            "version 0.1.0\n",
            "replace 0.2.0 -1\n",
            "replace 0.2.0 +1\n",
            "replace 0.2.0\n",
            "replace 0.2.0 26 extra\n",
            &format!("replace {} 26\n", "1".repeat(MAX_VERSION_BYTES + 1)),
        ] {
            assert_eq!(PeerMessage::from_line(invalid), None, "{invalid:?}");
        }
        assert_eq!(
            InstanceVersion::from_version_reply(&v("0.2.0-rc.1", 26).to_version_reply()),
            Some(v("0.2.0-rc.1", 26))
        );
    }
}
