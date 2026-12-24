//! Stdio transport: newline-delimited JSON-RPC over a child process.
//!
//! Security properties:
//! * the command is executed directly, never as a shell command line (Windows
//!   batch files such as `npx.cmd` need `cmd.exe`, which the Rust standard
//!   library invokes with escaped arguments);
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{McpError, McpResult};
use crate::jsonrpc::{self, Incoming};
use crate::protocol::is_modern_version;
use crate::transport::{
    LineRead, MAX_MESSAGE_BYTES, Transport, TransportEventSender, read_line_capped,
};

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

/// Host variables forwarded to MCP servers. Together with
/// [`WINDOWS_ALLOWED_ENV_NAMES`] this covers the default set that the official
/// MCP SDKs forward on each platform, which servers are written against.
const ALLOWED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    // Linux and BSD desktop session, which `XDG_*` alone describes only in part.
    // These hold addresses and paths, never key material. Name each one here:
    // forwarding more of the host environment could expose secrets.
    #[cfg(all(unix, not(target_os = "macos")))]
    "DISPLAY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "WAYLAND_DISPLAY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "XAUTHORITY",
    #[cfg(all(unix, not(target_os = "macos")))]
    "DBUS_SESSION_BUS_ADDRESS",
    #[cfg(all(unix, not(target_os = "macos")))]
    "SSH_AUTH_SOCK",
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
/// Additional names forwarded on Windows only, in upper case.
const WINDOWS_ALLOWED_ENV_NAMES: &[&str] = &[
    "HOMEDRIVE",
    "HOMEPATH",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "USERNAME",
    "WINDIR",
];
const ALLOWED_ENV_PREFIXES: &[&str] = &["LC_", "XDG_"];

/// Extensions that `CreateProcessW` (or, for batch files, the Rust standard
/// library through `cmd.exe`) can launch, in the default `PATHEXT` order.
const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[".com", ".exe", ".bat", ".cmd"];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Compares environment variable names. Windows treats them as
/// case-insensitive and usually spells the search path `Path`.
///
/// This and the other helpers taking `windows` receive the platform as an
/// argument, so the Windows rules are unit tested on every host.
fn env_names_match(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn is_allowed_host_var(name: &str, windows: bool) -> bool {
    let name = if windows {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    ALLOWED_ENV_NAMES.contains(&name.as_str())
        || (windows && WINDOWS_ALLOWED_ENV_NAMES.contains(&name.as_str()))
        || ALLOWED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Collects secret values from `config_env` to scrub from stderr diagnostics
/// and error messages. Safe allow-listed host variables (e.g. `PATH`, `HOME`)
/// and short values (`< 4` bytes) are excluded. A configured `USERNAME` is
/// still scrubbed on Windows, because servers also use that name for logins.
fn collect_secret_redactions(config_env: &BTreeMap<String, String>, windows: bool) -> Vec<String> {
    let mut secrets = Vec::new();
    for (key, value) in config_env {
        if is_allowed_host_var(key, windows) && !env_names_match(key, "USERNAME", windows) {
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
fn standard_user_bins(home: Option<&Path>, windows: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !windows {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    }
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
    augmented_path_for(host_path, home, cfg!(windows))
}

fn augmented_path_for(host_path: Option<&OsStr>, home: Option<&Path>, windows: bool) -> OsString {
    let mut entries: Vec<PathBuf> = host_path
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    for dir in standard_user_bins(home, windows) {
        if !entries.contains(&dir) {
            entries.push(dir);
        }
    }
    std::env::join_paths(entries).unwrap_or_else(|_| host_path.unwrap_or_default().to_owned())
}

/// Computes the complete environment for an MCP subprocess.
///
/// Only allow-listed host variables are forwarded; `config_env` is applied
/// on top. Everything else (notably `*_API_KEY` variables) is dropped. The
/// search path is always stored under the key `PATH`, whatever its spelling
/// on Windows.
pub fn build_child_env<I>(
    host: I,
    config_env: &BTreeMap<String, String>,
) -> McpResult<BTreeMap<OsString, OsString>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    build_child_env_for(host, config_env, cfg!(windows))
}

fn build_child_env_for<I>(
    host: I,
    config_env: &BTreeMap<String, String>,
    windows: bool,
) -> McpResult<BTreeMap<OsString, OsString>>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env = BTreeMap::new();
    let mut host_path = None;
    let mut home = None;
    for (key, value) in host {
        let Some(name) = key.to_str() else { continue };
        if !is_allowed_host_var(name, windows) {
            continue;
        }
        if env_names_match(name, "PATH", windows) {
            // Inserted below under the canonical key, once it is known
            // whether the server configuration replaces it.
            host_path = Some(value);
            continue;
        }
        if env_names_match(name, "HOME", windows) || env_names_match(name, "USERPROFILE", windows) {
            home = Some(PathBuf::from(&value));
        }
        env.insert(key, value);
    }
    let mut configured_path = None;
    for (key, value) in config_env {
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(McpError::InvalidConfig(format!(
                "invalid environment variable `{key}`"
            )));
        }
        if env_names_match(key, "PATH", windows) {
            configured_path = Some(OsString::from(value));
            continue;
        }
        if windows {
            // Drop a host variable that differs only in case, so that the map
            // holds one entry per variable and the configured value wins.
            env.retain(|existing: &OsString, _| !existing.eq_ignore_ascii_case(key));
        }
        env.insert(OsString::from(key), OsString::from(value));
    }
    env.insert(
        OsString::from("PATH"),
        configured_path
            .unwrap_or_else(|| augmented_path_for(host_path.as_deref(), home.as_deref(), windows)),
    );
    Ok(env)
}

/// Lists the suffixes to try, in order, when looking for `command`.
///
/// On Windows an extensionless file is normally a POSIX shell script (Node.js
/// installs `npx` next to `npx.cmd`) that `CreateProcessW` rejects, so the bare
/// name is skipped in favour of the `PATHEXT` extensions. `PATHEXT` entries that
/// cannot be launched directly, such as `.JS`, are ignored.
fn executable_suffixes(command: &str, pathext: Option<&OsStr>, windows: bool) -> Vec<String> {
    if !windows {
        return vec![String::new()];
    }
    let is_launchable = |ext: &str| WINDOWS_EXECUTABLE_EXTENSIONS.contains(&ext);
    let mut suffixes: Vec<String> = pathext
        .unwrap_or_default()
        .to_string_lossy()
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| is_launchable(ext))
        .collect();
    if suffixes.is_empty() {
        suffixes.extend(WINDOWS_EXECUTABLE_EXTENSIONS.iter().map(|&ext| ext.into()));
    }
    if let Some(ext) = Path::new(command).extension() {
        let ext = format!(".{}", ext.to_string_lossy().to_ascii_lowercase());
        if is_launchable(&ext) {
            suffixes.insert(0, String::new());
        } else {
            // The dot may belong to the name (`python3.11`), so look for
            // `python3.11.exe` before the literal file.
            suffixes.push(String::new());
        }
    }
    suffixes
}

/// Resolves `command` against the `PATH` (and, on Windows, `PATHEXT`) of the
/// child environment `env`, so a missing executable produces an actionable
/// error instead of an opaque spawn failure.
fn resolve_command(
    command: &str,
    env: &BTreeMap<OsString, OsString>,
    windows: bool,
) -> McpResult<PathBuf> {
    let pathext = env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATHEXT"))
        .map(|(_, value)| value.as_os_str());
    let suffixes = executable_suffixes(command, pathext, windows);
    let candidate = Path::new(command);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return suffixes
            .iter()
            .map(|suffix| PathBuf::from(format!("{command}{suffix}")))
            // An explicit path to an extensionless file is still honoured when
            // there is no launchable sibling.
            .chain([candidate.to_path_buf()])
            .find(|path| path.is_file())
            .ok_or_else(|| McpError::Spawn {
                command: command.to_owned(),
                message: "command not found: no such file".into(),
            });
    }
    let path = env.get(OsStr::new("PATH")).cloned().unwrap_or_default();
    for dir in std::env::split_paths(&path) {
        for suffix in &suffixes {
            let full = dir.join(format!("{command}{suffix}"));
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

#[cfg(unix)]
mod unix_pg {
    pub(super) const SIGTERM: i32 = 15;
    pub(super) const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// Converts a child PID into a safe negative process-group target
    /// (`-pgid`) for `kill(2)`, rejecting values `<= 1` or exceeding
    /// `i32::MAX` so we never accidentally signal PID `0`, `-1`, or `1`.
    pub(super) fn pgid_target(pgid: u32) -> Option<i32> {
        let pid = i32::try_from(pgid).ok()?;
        if pid <= 1 {
            return None;
        }
        pid.checked_neg()
    }

    /// Sends `sig` to every process in process group `pgid`.
    pub(super) fn signal_process_group(pgid: u32, sig: i32) -> bool {
        let Some(target) = pgid_target(pgid) else {
            return false;
        };
        // SAFETY: `target` is strictly `< -1`, so POSIX `kill(target, sig)`
        // addresses only the dedicated process group `-target` created via
        // `Command::process_group(0)`.
        unsafe { kill(target, sig) == 0 }
    }

    /// Returns `true` if at least one process still exists in process group `pgid`.
    ///
    /// Treats `EPERM` (`ErrorKind::PermissionDenied`) as alive because a process
    /// in the group may have changed credentials (e.g. a setuid helper); only
    /// `ESRCH` (or an invalid PGID target) indicates the group is gone.
    /// Note: zombie members still count as alive until reaped, so callers polling
    /// this helper may wait up to `REAP_KILL_WAIT` in containers whose PID 1
    /// does not reap orphaned zombies.
    pub(super) fn is_process_group_alive(pgid: u32) -> bool {
        let Some(target) = pgid_target(pgid) else {
            return false;
        };
        // SAFETY: `target` is strictly `< -1`, so `kill(target, 0)` probes
        // whether any process remains in process group `-target` without
        // delivering a signal.
        if unsafe { kill(target, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
    }
}

/// Process groups of running servers, for an exit that cannot wait for the
/// normal shutdown.
#[cfg(unix)]
mod live_groups {
    use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard, TryLockError};
    use std::time::{Duration, Instant};

    use super::unix_pg;

    /// Longest wait for a server that is being started at this very moment.
    const SPAWN_SETTLE_WAIT: Duration = Duration::from_millis(250);

    static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    /// Held for reading from before a server is spawned until it is in [`GROUPS`],
    /// so that [`kill_all`] cannot miss it.
    static SPAWNING: RwLock<()> = RwLock::new(());

    pub(super) fn spawning() -> RwLockReadGuard<'static, ()> {
        SPAWNING.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a process group listed until it is dropped.
    pub(super) struct Registration(u32);

    impl Registration {
        pub(super) fn new(pgid: u32) -> Self {
            super::lock(&GROUPS).push(pgid);
            Self(pgid)
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            let mut groups = super::lock(&GROUPS);
            if let Some(index) = groups.iter().position(|pgid| *pgid == self.0) {
                groups.swap_remove(index);
            }
        }
    }

    pub(super) fn kill_all() {
        let deadline = Instant::now() + SPAWN_SETTLE_WAIT;
        loop {
            match SPAWNING.try_write() {
                Ok(guard) => {
                    // Never released, so no server can start before the exit.
                    std::mem::forget(guard);
                    break;
                }
                Err(TryLockError::Poisoned(err)) => {
                    std::mem::forget(err.into_inner());
                    break;
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => break,
            }
        }
        for pgid in super::lock(&GROUPS).iter() {
            unix_pg::signal_process_group(*pgid, unix_pg::SIGKILL);
        }
    }
}

/// Kills every running stdio server and its process group with `SIGKILL`.
///
/// Only for a process that is about to end without the normal shutdown: no
/// server can be started afterwards, and attempts to do so block. It needs no
/// async runtime, does not log and returns within a fraction of a second.
#[cfg(unix)]
pub fn kill_all_servers_before_exit() {
    live_groups::kill_all();
}

#[cfg(target_os = "linux")]
mod linux_parent_death {
    use std::io;

    const PR_SET_PDEATHSIG: i32 = 1;

    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
        fn getppid() -> i32;
    }

    /// Asks the kernel to send `SIGTERM` to `cmd`'s process if Shale dies
    /// without shutting it down (`SIGKILL`, OOM kill, crash).
    ///
    /// The kernel fires this when the *thread* that spawned the child exits,
    /// not only the whole process. The engine spawns servers from Tokio worker
    /// threads, which live until the runtime shuts down. Do not move the spawn
    /// to `spawn_blocking` or a short-lived thread: the server would be
    /// terminated when that thread exits.
    ///
    /// Only the direct child is covered, because the setting is cleared on
    /// `fork`; servers must pass termination on to their own children.
    pub(super) fn terminate_with_parent(cmd: &mut tokio::process::Command) {
        let expected_parent = std::process::id();
        // SAFETY: the closure runs in the forked child before `exec`. It only
        // makes the async-signal-safe `prctl` and `getppid` calls and builds
        // `io::Error`s from integers, so it neither allocates nor takes locks.
        unsafe {
            cmd.pre_exec(move || {
                if prctl(
                    PR_SET_PDEATHSIG,
                    std::ffi::c_ulong::from(super::unix_pg::SIGTERM.unsigned_abs()),
                ) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                // If Shale died before `prctl` took effect no signal will come,
                // so do not start the server at all.
                if u32::try_from(getppid()) != Ok(expected_parent) {
                    return Err(io::Error::from(io::ErrorKind::BrokenPipe));
                }
                Ok(())
            });
        }
    }
}

#[cfg(any(windows, test))]
#[allow(dead_code)]
mod windows_job_abi {
    /// Win32 `IO_COUNTERS` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct IoCounters {
        pub read_operation_count: u64,
        pub write_operation_count: u64,
        pub other_operation_count: u64,
        pub read_transfer_count: u64,
        pub write_transfer_count: u64,
        pub other_transfer_count: u64,
    }

    /// Win32 `JOBOBJECT_BASIC_LIMIT_INFORMATION` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct JobObjectBasicLimitInformation {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    /// Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct JobObjectExtendedLimitInformation {
        pub basic_limit_information: JobObjectBasicLimitInformation,
        pub io_info: IoCounters,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }

    #[cfg(windows)]
    pub(super) const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    #[cfg(windows)]
    pub(super) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
}

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;
    use std::ptr;

    use super::windows_job_abi::{
        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JobObjectBasicLimitInformation, JobObjectExtendedLimitInformation,
    };

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    /// Owns a Windows Job Object configured with
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so closing or dropping it
    /// terminates the direct child and all of its descendants.
    ///
    /// Note: `std::process::Command` does not expose the child's primary thread
    /// handle for `CREATE_SUSPENDED` + `ResumeThread`, so `AssignProcessToJobObject`
    /// runs immediately after `spawn()`. There is a narrow race window where a
    /// wrapper that forks immediately before assignment could spawn a grandchild
    /// outside the job.
    pub(super) struct WindowsJobObject {
        handle: Handle,
    }

    // SAFETY: Windows kernel Job Object handles are thread-safe and may be
    // transferred across threads and closed from any thread.
    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        /// Creates a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and
        /// assigns `process_handle` to it.
        pub(super) fn assign_process(process_handle: Handle) -> std::io::Result<Self> {
            if process_handle.is_null() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "null child process handle",
                ));
            }
            // SAFETY: Passing null security attributes and null name creates an
            // anonymous Job Object owned by this process.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Self { handle };

            let info = JobObjectExtendedLimitInformation {
                basic_limit_information: JobObjectBasicLimitInformation {
                    limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..JobObjectBasicLimitInformation::default()
                },
                ..JobObjectExtendedLimitInformation::default()
            };
            let info_len = u32::try_from(std::mem::size_of::<JobObjectExtendedLimitInformation>())
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "job info struct size overflow",
                    )
                })?;

            // SAFETY: `job.handle` is a valid Job Object handle and `info`
            // matches Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` ABI.
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    info_len,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }

            // SAFETY: `job.handle` is a valid Job Object handle and
            // `process_handle` is the live handle of the spawned child.
            let assigned = unsafe { AssignProcessToJobObject(job.handle, process_handle) };
            if assigned == 0 {
                return Err(std::io::Error::last_os_error());
            }

            Ok(job)
        }

        /// Forcefully terminates all processes in the job.
        pub(super) fn terminate(&self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is a valid Job Object handle owned by `self`.
                unsafe {
                    let _ = TerminateJobObject(self.handle, 1);
                }
            }
        }
    }

    impl Drop for WindowsJobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` is a valid, exclusively owned handle.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }
}

/// Owns the spawned stdio child along with its OS-level process-tree handle so
/// wrappers (`npx`, `uvx`, `docker`, etc.) never orphan grandchild processes.
struct ManagedChild {
    child: Option<Child>,
    /// Set to `true` only once `shutdown_and_reap` has completed reaping the
    /// child and its process tree, so `Drop` knows whether a fallback
    /// process-group `SIGKILL` / Job Object termination is still required.
    tree_reaped: bool,
    /// Process group ID on Unix (equal to the child's PID when spawned with
    /// `process_group(0)`), captured at spawn time so grandchildren can still
    /// be signalled even after the direct child exits.
    #[cfg(unix)]
    pgid: Option<u32>,
    /// Lists `pgid` for [`kill_all_servers_before_exit`]. Fields are dropped after
    /// `Drop::drop` has run, so the group stays listed until it was dealt with.
    #[cfg(unix)]
    _registration: Option<live_groups::Registration>,
    /// Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on Windows so
    /// closing/dropping the handle terminates the entire process tree.
    #[cfg(windows)]
    job: Option<windows_job::WindowsJobObject>,
}

impl ManagedChild {
    #[cfg(unix)]
    async fn wait_for_process_group_exit(pgid: u32, max_wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            if !unix_pg::is_process_group_alive(pgid) {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let sleep_for = (deadline - now).min(PROCESS_GROUP_POLL_INTERVAL);
            tokio::time::sleep(sleep_for).await;
        }
    }

    #[cfg(unix)]
    async fn finish_unix_shutdown(child: &mut Child, pgid: Option<u32>, child_reaped: bool) {
        if !child_reaped {
            let term_deadline = tokio::time::Instant::now() + SHUTDOWN_TERM_GRACE;
            if let Some(pgid) = pgid {
                unix_pg::signal_process_group(pgid, unix_pg::SIGTERM);
            }
            if tokio::time::timeout(SHUTDOWN_TERM_GRACE, child.wait())
                .await
                .is_ok()
            {
                // Direct child exited on SIGTERM; wait for any remaining
                // grandchildren up to the same deadline, then SIGKILL.
                if let Some(pgid) = pgid {
                    let remaining =
                        term_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if !Self::wait_for_process_group_exit(pgid, remaining).await {
                        unix_pg::signal_process_group(pgid, unix_pg::SIGKILL);
                        let _ = Self::wait_for_process_group_exit(pgid, REAP_KILL_WAIT).await;
                    }
                }
            } else {
                let kill_deadline = tokio::time::Instant::now() + REAP_KILL_WAIT;
                if let Some(pgid) = pgid {
                    unix_pg::signal_process_group(pgid, unix_pg::SIGKILL);
                }
                let _ = child.kill().await;
                let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
                if let Some(pgid) = pgid {
                    let remaining =
                        kill_deadline.saturating_duration_since(tokio::time::Instant::now());
                    let _ = Self::wait_for_process_group_exit(pgid, remaining).await;
                }
            }
        } else if let Some(pgid) = pgid
            && unix_pg::is_process_group_alive(pgid)
        {
            // Direct child already exited, but one or more grandchildren
            // are still running in its process group.
            unix_pg::signal_process_group(pgid, unix_pg::SIGTERM);
            if !Self::wait_for_process_group_exit(pgid, SHUTDOWN_TERM_GRACE).await {
                unix_pg::signal_process_group(pgid, unix_pg::SIGKILL);
                let _ = Self::wait_for_process_group_exit(pgid, REAP_KILL_WAIT).await;
            }
        }
    }

    #[cfg(windows)]
    async fn finish_windows_shutdown(
        child: &mut Child,
        job: &mut Option<windows_job::WindowsJobObject>,
        child_reaped: bool,
    ) {
        if !child_reaped {
            if let Some(job) = job.as_ref() {
                job.terminate();
            }
            let _ = child.kill().await;
            let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
        }
        // Dropping `job` closes the Job Object handle and terminates
        // any remaining descendants via JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        drop(job.take());
    }

    /// Gracefully shuts down and reaps the child and its entire process tree:
    ///
    /// * Unix: wait `SHUTDOWN_GRACE` after stdin EOF -> `SIGTERM` to `-pgid` ->
    ///   wait `SHUTDOWN_TERM_GRACE` -> `SIGKILL` to `-pgid` -> reap.
    /// * Windows: wait `SHUTDOWN_GRACE` after stdin EOF -> terminate & close
    ///   Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) -> reap.
    ///
    /// If this future is cancelled mid-escalation (e.g. during app quit's drain
    /// timeout), `ManagedChild::drop` immediately sends `SIGKILL` to `-pgid`
    /// (or terminates and closes the Windows Job Object) so grandchildren are
    /// never orphaned.
    async fn shutdown_and_reap(mut self) {
        let Some(child) = self.child.as_mut() else {
            self.tree_reaped = true;
            return;
        };

        let child_reaped = matches!(child.try_wait(), Ok(Some(_)))
            || tokio::time::timeout(SHUTDOWN_GRACE, child.wait())
                .await
                .is_ok();

        #[cfg(unix)]
        Self::finish_unix_shutdown(child, self.pgid, child_reaped).await;

        #[cfg(windows)]
        Self::finish_windows_shutdown(child, &mut self.job, child_reaped).await;

        #[cfg(not(any(unix, windows)))]
        if !child_reaped {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
        }

        self.tree_reaped = true;
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.tree_reaped {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            unix_pg::signal_process_group(pgid, unix_pg::SIGKILL);
        }
        #[cfg(windows)]
        {
            if let Some(job) = self.job.as_ref() {
                job.terminate();
            }
            drop(self.job.take());
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::time::timeout(REAP_KILL_WAIT, child.wait()).await;
                });
            }
        }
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
    child: tokio::sync::Mutex<Option<ManagedChild>>,
    /// Set once a modern revision is negotiated; see [`dispatch`].
    modern: AtomicBool,
    /// The server may repeat what the user entered, so its output is not logged.
    withhold_output: AtomicBool,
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
        events: TransportEventSender,
    ) -> McpResult<Arc<Self>> {
        if command.trim().is_empty() || command.contains('\0') {
            return Err(McpError::InvalidConfig("empty or invalid command".into()));
        }
        if args.iter().any(|a| a.contains('\0')) {
            return Err(McpError::InvalidConfig("argument contains NUL".into()));
        }
        let env = build_child_env(std::env::vars_os(), config_env)?;
        let program = resolve_command(command, &env, cfg!(windows))?;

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
        #[cfg(target_os = "linux")]
        linux_parent_death::terminate_with_parent(&mut cmd);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        #[cfg(unix)]
        let _spawning = live_groups::spawning();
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
            #[cfg(unix)]
            _registration: pgid.map(live_groups::Registration::new),
            #[cfg(windows)]
            job,
        };

        let shared = Arc::new(Shared {
            pending: Mutex::new(PendingState::default()),
            stderr: Mutex::new(StderrRing::default()),
            redactions: collect_secret_redactions(config_env, cfg!(windows)),
            child: tokio::sync::Mutex::new(Some(managed)),
            modern: AtomicBool::new(false),
            withhold_output: AtomicBool::new(false),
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
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PrefixScanner<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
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

async fn reader_task(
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

    fn stop_logging_server_text(&self) {
        self.shared.withhold_output.store(true, Ordering::Relaxed);
    }

    async fn respond(&self, reply: Value) -> McpResult<()> {
        self.send_line(serde_json::to_string(&reply)?).await
    }

    fn set_protocol_version(&self, version: &str) {
        self.shared
            .modern
            .store(is_modern_version(version), Ordering::Relaxed);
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

    fn child_env(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        host(pairs).into_iter().collect()
    }

    /// Creates empty files called `names` in a fresh temporary directory.
    fn dir_with_files(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        dir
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
    fn child_env_forwards_only_named_desktop_session_vars() {
        let session = [
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XAUTHORITY", "/run/user/1000/xauth"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("SSH_AUTH_SOCK", "/run/user/1000/ssh-agent"),
        ];
        let mut vars = host(&session);
        // Similar names that are not on the list must stay behind.
        vars.extend(host(&[
            ("SSH_AUTH_TOKEN", "secret"),
            ("DBUS_SESSION_SECRET", "secret"),
            ("DISPLAY_PASSWORD", "secret"),
            ("GITHUB_TOKEN", "secret"),
        ]));
        let env = build_child_env(vars, &BTreeMap::new()).unwrap();

        let mut expected = BTreeMap::new();
        if cfg!(all(unix, not(target_os = "macos"))) {
            expected.extend(host(&session));
        }
        let mut forwarded = env;
        forwarded.remove(OsStr::new("PATH"));
        assert_eq!(forwarded, expected);
    }

    #[test]
    fn config_env_overrides_and_validates() {
        let cfg = BTreeMap::from([("PATH".to_owned(), "/custom".to_owned())]);
        let env = build_child_env(host(&[("PATH", "/usr/bin")]), &cfg).unwrap();
        assert_eq!(env[OsStr::new("PATH")], OsString::from("/custom"));
        let bad = BTreeMap::from([("A=B".to_owned(), "x".to_owned())]);
        assert!(build_child_env(host(&[]), &bad).is_err());
    }

    /// Default variables of the TypeScript and Python MCP SDKs.
    const SDK_DEFAULTS_WINDOWS: &[&str] = &[
        "APPDATA",
        "COMSPEC",
        "HOMEDRIVE",
        "HOMEPATH",
        "LOCALAPPDATA",
        "PATH",
        "PATHEXT",
        "PROCESSOR_ARCHITECTURE",
        "PROGRAMDATA",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMW6432",
        "SYSTEMDRIVE",
        "SYSTEMROOT",
        "TEMP",
        "USERNAME",
        "USERPROFILE",
        "WINDIR",
    ];
    const SDK_DEFAULTS_UNIX: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

    #[test]
    fn child_env_forwards_mcp_sdk_defaults() {
        for (names, windows) in [(SDK_DEFAULTS_WINDOWS, true), (SDK_DEFAULTS_UNIX, false)] {
            let pairs: Vec<_> = names.iter().map(|&name| (name, "value")).collect();
            let env = build_child_env_for(host(&pairs), &BTreeMap::new(), windows).unwrap();
            for name in names {
                assert!(env.contains_key(OsStr::new(name)), "{name} missing");
            }
        }
        // Windows spells most of these in mixed case.
        assert!(is_allowed_host_var("ProgramFiles(x86)", true));
        assert!(is_allowed_host_var("SystemDrive", true));
        assert!(!is_allowed_host_var("OpenAI_Api_Key", true));
        assert!(!is_allowed_host_var("USERNAME", false));
    }

    #[test]
    fn windows_child_env_merges_mixed_case_path_into_one_key() {
        let env = build_child_env_for(
            host(&[("Path", r"C:\nodejs"), ("UserProfile", "profile")]),
            &BTreeMap::new(),
            true,
        )
        .unwrap();
        let path_keys: Vec<_> = env
            .keys()
            .filter(|key| key.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(path_keys, [OsStr::new("PATH")]);

        let path = &env[OsStr::new("PATH")];
        // Compare the text, because `:` in `C:` separates entries on Unix hosts.
        assert!(path.to_string_lossy().starts_with(r"C:\nodejs"), "{path:?}");
        #[cfg(windows)]
        assert_eq!(
            std::env::split_paths(path).next(),
            Some(PathBuf::from(r"C:\nodejs"))
        );
        let entries: Vec<PathBuf> = std::env::split_paths(path).collect();
        assert!(entries.contains(&Path::new("profile").join(".local/bin")));
        for posix in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            assert!(!entries.contains(&PathBuf::from(posix)), "{posix} added");
        }
    }

    #[test]
    fn windows_config_env_overrides_host_vars_case_insensitively() {
        let config = BTreeMap::from([
            ("Path".to_owned(), "custom".to_owned()),
            ("temp".to_owned(), "configured".to_owned()),
        ]);
        let host_vars = [("PATH", "host-bin"), ("TEMP", "host-temp")];
        let env = build_child_env_for(host(&host_vars), &config, true).unwrap();
        assert_eq!(
            env,
            child_env(&[("PATH", "custom"), ("temp", "configured")])
        );

        // Elsewhere names differing in case are different variables.
        let env = build_child_env_for(host(&host_vars), &config, false).unwrap();
        assert_eq!(env[OsStr::new("Path")], OsString::from("custom"));
        assert_eq!(env[OsStr::new("TEMP")], OsString::from("host-temp"));
        assert!(
            env[OsStr::new("PATH")]
                .to_string_lossy()
                .starts_with("host-bin")
        );
    }

    #[test]
    fn configured_username_is_still_redacted_on_windows() {
        let config = BTreeMap::from([
            ("Username".to_owned(), "service-login".to_owned()),
            ("ProgramFiles".to_owned(), "program-dir".to_owned()),
        ]);
        assert_eq!(collect_secret_redactions(&config, true), ["service-login"]);
    }

    #[test]
    fn windows_resolution_prefers_launchable_file_over_posix_shim() {
        let dir = dir_with_files(&["npx", "npx.cmd", "npx.js", "tool.exe", "tool.cmd"]);
        // Start from the host spelling `Path` to cover the merged environment.
        let env = build_child_env_for(
            [
                (OsString::from("Path"), dir.path().as_os_str().to_owned()),
                (
                    OsString::from("PathExt"),
                    OsString::from(".JS;.COM;.EXE;.BAT;.CMD"),
                ),
            ],
            &BTreeMap::new(),
            true,
        )
        .unwrap();
        let resolve = |command: &str| resolve_command(command, &env, true).unwrap();
        assert_eq!(resolve("npx"), dir.path().join("npx.cmd"));
        assert_eq!(resolve("npx.cmd"), dir.path().join("npx.cmd"));
        assert_eq!(resolve("tool"), dir.path().join("tool.exe"));

        // The same applies to an explicit path to the shim.
        let shim = dir.path().join("npx");
        assert_eq!(resolve(shim.to_str().unwrap()), dir.path().join("npx.cmd"));
        // Unix keeps using the exact name.
        assert_eq!(resolve_command("npx", &env, false).unwrap(), shim);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_command_picks_npx_cmd_on_windows() {
        let dir = dir_with_files(&["npx", "npx.cmd"]);
        let env = build_child_env(
            [(OsString::from("Path"), dir.path().as_os_str().to_owned())],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            resolve_command("npx", &env, cfg!(windows)).unwrap(),
            dir.path().join("npx.cmd")
        );
    }

    #[test]
    fn windows_suffixes_follow_pathext_and_fall_back() {
        let suffixes = |command, pathext: Option<&str>| {
            executable_suffixes(command, pathext.map(OsStr::new), true)
        };
        assert_eq!(suffixes("npx", Some(".CMD;.EXE")), [".cmd", ".exe"]);
        for unusable in [None, Some(""), Some(".JS;.PY")] {
            assert_eq!(suffixes("npx", unusable), WINDOWS_EXECUTABLE_EXTENSIONS);
        }
        assert_eq!(suffixes("npx.CMD", Some(".EXE")), ["", ".exe"]);
        assert_eq!(suffixes("python3.11", Some(".EXE")), [".exe", ""]);
        assert_eq!(executable_suffixes("npx", None, false), [""]);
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
        let env = child_env(&[("PATH", "/usr/bin")]);
        let err = resolve_command("definitely-not-a-real-binary-xyz", &env, cfg!(windows))
            .unwrap_err()
            .to_string();
        assert!(err.contains("command not found"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn pgid_target_rejects_invalid_and_negates_valid() {
        assert_eq!(unix_pg::pgid_target(0), None);
        assert_eq!(unix_pg::pgid_target(1), None);
        assert_eq!(unix_pg::pgid_target(u32::MAX), None);
        assert_eq!(unix_pg::pgid_target(i32::MAX as u32 + 1), None);
        assert_eq!(unix_pg::pgid_target(2), Some(-2));
        assert_eq!(unix_pg::pgid_target(42_424), Some(-42_424));
    }

    #[test]
    fn windows_job_abi_sizes_match_win32_contract() {
        use windows_job_abi::{
            IoCounters, JobObjectBasicLimitInformation, JobObjectExtendedLimitInformation,
        };
        assert_eq!(std::mem::size_of::<IoCounters>(), 48);
        let expected_basic = if std::mem::size_of::<usize>() == 8 {
            64
        } else {
            48
        };
        let expected_extended = if std::mem::size_of::<usize>() == 8 {
            144
        } else {
            112
        };
        assert_eq!(
            std::mem::size_of::<JobObjectBasicLimitInformation>(),
            expected_basic
        );
        assert_eq!(
            std::mem::size_of::<JobObjectExtendedLimitInformation>(),
            expected_extended
        );
    }

    #[test]
    fn extract_oversized_response_id_handles_valid_and_edge_cases() {
        // Standard numeric id before truncated result.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42,"result":{"text":"abc"#),
            Some(42)
        );
        // Zero id is valid.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":0,"result":"huge"#),
            Some(0)
        );
        // String-echoed client id.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"108","result":"huge"#),
            Some(108)
        );
        // Leading whitespace, id before jsonrpc, pretty-printed spacing.
        assert_eq!(
            extract_oversized_response_id(
                b"  \t { \"id\" : 7 , \"jsonrpc\" : \"2.0\" , \"result\" : \"huge"
            ),
            Some(7)
        );
        // Id before huge result when jsonrpc would appear at the end (outside prefix).
        assert_eq!(
            extract_oversized_response_id(br#"{"id":9,"result":"very_long_truncated_payload"#),
            Some(9)
        );
        // Trailing partial UTF-8 sequence inside truncated result string does not break id extraction.
        let mut partial_utf8 = br#"{"jsonrpc":"2.0","id":19,"result":"hello "#.to_vec();
        partial_utf8.extend_from_slice(&[0xF0, 0x9F]); // incomplete 4-byte emoji
        assert_eq!(extract_oversized_response_id(&partial_utf8), Some(19));

        // Server-initiated request (has top-level `method` after `id`) must NOT match a client id.
        assert_eq!(
            extract_oversized_response_id(
                br#"{"jsonrpc":"2.0","id":42,"method":"ping","params":{"pad":"aaa"#
            ),
            None
        );
        // Notification with nested `id` inside `params` must NOT match.
        assert_eq!(
            extract_oversized_response_id(
                br#"{"jsonrpc":"2.0","method":"notifications/log","params":{"id":42,"data":"aaa"#
            ),
            None
        );
        // Nested `id` inside `result` must NOT be confused with top-level `id`.
        assert_eq!(
            extract_oversized_response_id(
                br#"{"jsonrpc":"2.0","result":{"id":99,"blob":"truncated_before_outer_id"#
            ),
            None
        );
        // Stray non-JSON log line must NOT match.
        assert_eq!(
            extract_oversized_response_id(br#"WARN: {"jsonrpc":"2.0","id":42,"result":"x"#),
            None
        );
        // Wrong jsonrpc version must NOT match.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"1.0","id":42,"result":"x"#),
            None
        );
        // Truncated numeric id at the end of the prefix buffer must NOT be misparsed.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42"#),
            None
        );
        // Truncated string id at the end of the prefix buffer must NOT be misparsed.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"42"#),
            None
        );
        // Null, negative, floating-point, leading-zero, or non-numeric string ids return None.
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700"#),
            None
        );
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":-5,"result":"x"#),
            None
        );
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":42.5,"result":"x"#),
            None
        );
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":01,"result":"x"#),
            None
        );
        assert_eq!(
            extract_oversized_response_id(br#"{"jsonrpc":"2.0","id":"abc","result":"x"#),
            None
        );
    }

    #[test]
    fn fail_pending_oversized_only_fails_matching_request() {
        let shared = Shared {
            pending: Mutex::new(PendingState::default()),
            stderr: Mutex::new(StderrRing::default()),
            redactions: Vec::new(),
            child: tokio::sync::Mutex::new(None),
            modern: AtomicBool::new(false),
            withhold_output: AtomicBool::new(false),
        };
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        let (tx3, mut rx3) = oneshot::channel();
        {
            let mut state = lock(&shared.pending);
            state.map.insert(1, tx1);
            state.map.insert(2, tx2);
            state.map.insert(3, tx3);
        }

        assert!(shared.fail_pending_oversized(2));
        assert!(!shared.fail_pending_oversized(999));

        assert!(matches!(
            rx2.try_recv(),
            Ok(Err(McpError::ResponseTooLarge(MAX_MESSAGE_BYTES)))
        ));
        assert!(rx1.try_recv().is_err());
        assert!(rx3.try_recv().is_err());
        assert_eq!(lock(&shared.pending).map.len(), 2);
    }
}
