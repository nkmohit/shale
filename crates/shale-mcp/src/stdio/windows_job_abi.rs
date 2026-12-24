// Only Windows reads these fields. The underscore tells the compiler so.

/// Win32 `IO_COUNTERS` layout from `<winnt.h>`.
#[repr(C)]
#[derive(Default)]
pub(super) struct IoCounters {
    pub _read_operation_count: u64,
    pub _write_operation_count: u64,
    pub _other_operation_count: u64,
    pub _read_transfer_count: u64,
    pub _write_transfer_count: u64,
    pub _other_transfer_count: u64,
}

/// Win32 `JOBOBJECT_BASIC_LIMIT_INFORMATION` layout from `<winnt.h>`.
#[repr(C)]
#[derive(Default)]
pub(super) struct JobObjectBasicLimitInformation {
    pub _per_process_user_time_limit: i64,
    pub _per_job_user_time_limit: i64,
    pub _limit_flags: u32,
    pub _minimum_working_set_size: usize,
    pub _maximum_working_set_size: usize,
    pub _active_process_limit: u32,
    pub _affinity: usize,
    pub _priority_class: u32,
    pub _scheduling_class: u32,
}

/// Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` layout from `<winnt.h>`.
#[repr(C)]
#[derive(Default)]
pub(super) struct JobObjectExtendedLimitInformation {
    pub _basic_limit_information: JobObjectBasicLimitInformation,
    pub _io_info: IoCounters,
    pub _process_memory_limit: usize,
    pub _job_memory_limit: usize,
    pub _peak_process_memory_used: usize,
    pub _peak_job_memory_used: usize,
}

#[cfg(windows)]
pub(super) const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
#[cfg(windows)]
pub(super) const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
