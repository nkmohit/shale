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
