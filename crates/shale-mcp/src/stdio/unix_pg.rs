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
