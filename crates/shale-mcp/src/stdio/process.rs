//! A server process and how it is stopped with all its children.

#[cfg(unix)]
use std::time::Duration;

use tokio::process::Child;

#[cfg(windows)]
use super::windows_job;
#[cfg(unix)]
use super::{PROCESS_GROUP_POLL_INTERVAL, SHUTDOWN_TERM_GRACE, live_groups, unix_pg};
use super::{REAP_KILL_WAIT, SHUTDOWN_GRACE};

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
    /// Lists `pgid` for [`kill_all_servers_before_exit`]. Fields are dropped after
    /// `Drop::drop` has run, so the group stays listed until it was dealt with.
    #[cfg(unix)]
    pub(super) _registration: Option<live_groups::Registration>,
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
