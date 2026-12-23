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
//! exits before it opens SQLite, the keychain, or a window.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// How long a second launch keeps trying to reach or replace the current owner.
///
/// Longer than the bounded shutdown sequence, so relaunching while the previous
/// instance is still draining waits for it instead of failing.
pub const DEFAULT_CLAIM_TIMEOUT: Duration = Duration::from_secs(10);

const CLAIM_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Upper bound for one request/acknowledgement exchange, on both sides.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest protocol line accepted from a peer.
const MAX_LINE_BYTES: u64 = 64;

const ACK_LINE: &str = "ok\n";

/// What a second launch asks the running instance to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRequest {
    /// Open another workspace window (plain `shale`).
    OpenWindow,
    /// Activate Quick Ask (`shale --quick-ask`).
    QuickAsk,
}

impl LaunchRequest {
    fn as_line(self) -> &'static str {
        match self {
            Self::OpenWindow => "open-window\n",
            Self::QuickAsk => "quick-ask\n",
        }
    }

    fn from_line(line: &str) -> Option<Self> {
        [Self::OpenWindow, Self::QuickAsk]
            .into_iter()
            .find(|request| request.as_line() == line)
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

        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(&lock_path)?;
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

/// Outcome of [`claim_or_forward`].
#[derive(Debug)]
pub enum LaunchClaim {
    /// This process should start. The lock is `None` for in-memory databases and
    /// when the filesystem cannot provide locks.
    Primary(Option<Arc<InstanceLock>>),
    /// The running instance accepted the request; this process should exit.
    Forwarded,
}

/// Claims `db_path` for this process, or hands `request` to the live owner.
///
/// Both are retried until `timeout`, which covers an owner that is still
/// starting (no endpoint yet) or shutting down (lock about to be released).
/// Failing to create or lock the lock file never prevents startup.
///
/// # Errors
///
/// Fails when a live process keeps the lock but does not accept the request.
pub fn claim_or_forward(
    db_path: &Path,
    request: LaunchRequest,
    timeout: Duration,
) -> anyhow::Result<LaunchClaim> {
    if db_path.as_os_str() == ":memory:" {
        return Ok(LaunchClaim::Primary(None));
    }
    let deadline = Instant::now() + timeout;
    loop {
        match InstanceLock::try_acquire(db_path) {
            Ok(Some(lock)) => return Ok(LaunchClaim::Primary(Some(Arc::new(lock)))),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    path = %db_path.display(),
                    error = %err,
                    "cannot lock the database for a single instance; starting without the guard"
                );
                return Ok(LaunchClaim::Primary(None));
            }
        }
        let forward_err = match forward_request(db_path, request) {
            Ok(()) => return Ok(LaunchClaim::Forwarded),
            Err(err) => err,
        };
        if Instant::now() >= deadline {
            anyhow::bail!(
                "Shale is already running with the database at `{}` but did not respond ({forward_err}). Quit that instance or launch with `--db <other-path>`",
                db_path.display()
            );
        }
        std::thread::sleep(CLAIM_RETRY_INTERVAL);
    }
}

/// Sends `request` to the instance that owns `db_path` and waits for its reply.
fn forward_request(db_path: &Path, request: LaunchRequest) -> io::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(EXCHANGE_TIMEOUT, async {
                let mut stream = endpoint::connect(db_path).await?;
                stream.write_all(request.as_line().as_bytes()).await?;
                stream.flush().await?;
                if read_line(&mut stream).await? == ACK_LINE {
                    Ok(())
                } else {
                    Err(io::Error::other("the request was not accepted"))
                }
            })
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        })
}

/// Accepts launch requests for the database owned by `lock` and queues them on
/// `requests` until `stop` is cancelled.
///
/// Holding `lock` for the whole call guarantees that any endpoint found at bind
/// time is stale, and that this one is removed before a successor can bind.
pub async fn serve_launch_requests(
    lock: Arc<InstanceLock>,
    requests: mpsc::UnboundedSender<LaunchRequest>,
    stop: CancellationToken,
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
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok(stream) => {
                let requests = requests.clone();
                // A silent client must not hold up the next launch.
                tokio::spawn(async move {
                    let exchange = answer_request(stream, &requests);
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

async fn answer_request<S>(
    mut stream: S,
    requests: &mpsc::UnboundedSender<LaunchRequest>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = LaunchRequest::from_line(&read_line(&mut stream).await?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown launch request"))?;
    // Without an acknowledgement the client retries, then takes over once this
    // instance has released the lock.
    requests
        .send(request)
        .map_err(|_| io::Error::other("the window loop has stopped"))?;
    stream.write_all(ACK_LINE.as_bytes()).await?;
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
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(parent)
}

/// Name derived from the resolved lock path, so relative and absolute spellings
/// of one database agree across processes. FNV-1a is stable between builds,
/// unlike the standard library's hasher.
fn endpoint_name(db_path: &Path) -> io::Result<String> {
    let resolved = std::fs::canonicalize(sibling_path(db_path, ".lock"))?;
    let hash = resolved
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    Ok(format!("shale-{hash:016x}"))
}

#[cfg(unix)]
mod endpoint {
    use std::io;
    use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    use tokio::net::{UnixListener, UnixStream};

    use super::{endpoint_name, sibling_path};

    /// Socket locations in order of preference. The database directory is
    /// private, but its path can exceed the short `sockaddr_un` limit or its
    /// filesystem may not support sockets, so a per-user runtime (or temporary)
    /// directory is the fallback.
    fn candidates(db_path: &Path) -> io::Result<[PathBuf; 2]> {
        let fallback_dir = dirs::runtime_dir().unwrap_or_else(std::env::temp_dir);
        Ok([
            sibling_path(db_path, ".sock"),
            fallback_dir.join(format!("{}.sock", endpoint_name(db_path)?)),
        ])
    }

    pub(super) async fn connect(db_path: &Path) -> io::Result<UnixStream> {
        let [preferred, fallback] = candidates(db_path)?;
        match UnixStream::connect(preferred).await {
            Ok(stream) => Ok(stream),
            Err(_) => UnixStream::connect(fallback).await,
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
            self.listener.accept().await.map(|(stream, _)| stream)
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
    use std::io;
    use std::path::Path;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    use super::endpoint_name;

    fn pipe_name(db_path: &Path) -> io::Result<String> {
        Ok(format!(r"\\.\pipe\{}", endpoint_name(db_path)?))
    }

    pub(super) async fn connect(db_path: &Path) -> io::Result<NamedPipeClient> {
        ClientOptions::new().open(pipe_name(db_path)?)
    }

    /// Named pipes vanish with their owner, so there is no stale state to clear.
    /// The default security descriptor only lets the owning user write.
    pub(super) struct Listener {
        name: String,
        pending: NamedPipeServer,
    }

    impl Listener {
        pub(super) fn bind(db_path: &Path) -> io::Result<Self> {
            let name = pipe_name(db_path)?;
            let pending = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)?;
            Ok(Self { name, pending })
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
}
