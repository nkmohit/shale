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
// SAFETY: `&WindowsJobObject` only exposes `terminate`, and the kernel
// serializes concurrent `TerminateJobObject` calls on the same handle.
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
            _basic_limit_information: JobObjectBasicLimitInformation {
                _limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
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
