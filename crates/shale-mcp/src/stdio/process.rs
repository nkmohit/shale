//! Child process environment sanitization, command resolution, stderr ring buffer,
//! and cross-platform process-group / Job Object lifecycle management.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

use tokio::process::Child;

use crate::error::{McpError, McpResult};

#[cfg(unix)]
use super::PROCESS_GROUP_POLL_INTERVAL;
use super::{
    REAP_KILL_WAIT, SHUTDOWN_GRACE, SHUTDOWN_TERM_GRACE, STDERR_MAX_BYTES, STDERR_MAX_LINE_BYTES,
    STDERR_MAX_LINES,
};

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
pub(super) fn collect_secret_redactions(config_env: &BTreeMap<String, String>) -> Vec<String> {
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
pub(super) fn resolve_command(command: &str, path: &OsStr) -> McpResult<PathBuf> {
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

    pub(super) fn len(&self) -> usize {
        self.lines.len()
    }
}

#[cfg(unix)]
pub(super) mod unix_pg {
    pub(super) const SIGTERM: i32 = 15;
    pub(super) const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// Converts a child PID into a safe negative process-group target
    /// (`-pgid`) for `kill(2)`, rejecting values `<= 1` or exceeding
    /// `i32::MAX` so we never accidentally signal PID `0`, `-1`, or `1`.
    pub(in crate::stdio) fn pgid_target(pgid: u32) -> Option<i32> {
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

#[cfg(any(windows, test))]
pub(super) mod windows_job_abi {
    /// Win32 `IO_COUNTERS` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(in crate::stdio) struct IoCounters {
        _read_operation_count: u64,
        _write_operation_count: u64,
        _other_operation_count: u64,
        _read_transfer_count: u64,
        _write_transfer_count: u64,
        _other_transfer_count: u64,
    }

    /// Win32 `JOBOBJECT_BASIC_LIMIT_INFORMATION` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(in crate::stdio) struct JobObjectBasicLimitInformation {
        _per_process_user_time_limit: i64,
        _per_job_user_time_limit: i64,
        pub(in crate::stdio) limit_flags: u32,
        _minimum_working_set_size: usize,
        _maximum_working_set_size: usize,
        _active_process_limit: u32,
        _affinity: usize,
        _priority_class: u32,
        _scheduling_class: u32,
    }

    /// Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` layout from `<winnt.h>`.
    #[repr(C)]
    #[derive(Default)]
    pub(in crate::stdio) struct JobObjectExtendedLimitInformation {
        pub(in crate::stdio) basic_limit_information: JobObjectBasicLimitInformation,
        _io_info: IoCounters,
        _process_memory_limit: usize,
        _job_memory_limit: usize,
        _peak_process_memory_used: usize,
        _peak_job_memory_used: usize,
    }

    #[cfg(windows)]
    pub(super) const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    #[cfg(windows)]
    pub(super) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
}

#[cfg(windows)]
pub(super) mod windows_job {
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
    pub(in crate::stdio) struct WindowsJobObject {
        handle: Handle,
    }

    // SAFETY: Windows kernel Job Object handles are thread-safe and may be
    // transferred across threads and closed from any thread.
    unsafe impl Send for WindowsJobObject {}
    unsafe impl Sync for WindowsJobObject {}

    impl WindowsJobObject {
        /// Creates a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and
        /// assigns `process_handle` to it.
        pub(in crate::stdio) fn assign_process(process_handle: Handle) -> std::io::Result<Self> {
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
            debug_assert_eq!(
                info.basic_limit_information.limit_flags,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            );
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
        pub(in crate::stdio) fn terminate(&self) {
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
pub(super) struct ManagedChild {
    pub(super) child: Option<Child>,
    /// Set to `true` only once `shutdown_and_reap` has completed reaping the
    /// child and its process tree, so `Drop` knows whether a fallback
    /// process-group `SIGKILL` / Job Object termination is still required.
    pub(super) tree_reaped: bool,
    /// Process group ID on Unix (equal to the child's PID when spawned with
    /// `process_group(0)`), captured at spawn time so grandchildren can still
    /// be signalled even after the direct child exits.
    #[cfg(unix)]
    pub(super) pgid: Option<u32>,
    /// Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on Windows so
    /// closing/dropping the handle terminates the entire process tree.
    #[cfg(windows)]
    pub(super) job: Option<windows_job::WindowsJobObject>,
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
    pub(super) async fn shutdown_and_reap(mut self) {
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
