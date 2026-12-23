//! Terminal output for the GUI-subsystem Windows executable.

/// Connects stdout and stderr to the terminal that launched Shale, if any.
///
/// Windows gives a GUI-subsystem process no console, so `--help`, `--version`
/// and startup errors would print nothing. Call this only just before printing
/// and exiting. A running app must stay detached, because closing the terminal
/// or pressing Ctrl+C there would otherwise kill it without a clean shutdown.
///
/// This does nothing on other platforms, in debug builds (which already own a
/// console), and when the parent process has no console.
pub(crate) fn attach_parent_console() {
    #[cfg(windows)]
    win32::attach_parent_console();
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::fs::OpenOptions;
    use std::os::windows::io::IntoRawHandle;

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12_i32 as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
        fn GetFileType(file: *mut c_void) -> u32;
    }

    pub(super) fn attach_parent_console() {
        // Read the handles first: AttachConsole may replace them, which would
        // send `shale --version > version.txt` to the terminal instead.
        let inherited = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|stream| {
            // SAFETY: GetStdHandle takes any value and only reads process state.
            (stream, unsafe { GetStdHandle(stream) })
        });

        // SAFETY: AttachConsole has no pointer arguments. It fails without side
        // effects when there is no parent console or one is already attached.
        if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
            return;
        }

        for (stream, inherited_handle) in inherited {
            let handle = if is_usable(inherited_handle) {
                inherited_handle
            } else {
                match OpenOptions::new().read(true).write(true).open("CONOUT$") {
                    // The handle stays open until the process exits.
                    Ok(console) => console.into_raw_handle(),
                    Err(_) => continue,
                }
            };
            // SAFETY: `handle` is an open file, pipe or console handle that
            // nothing closes afterwards. On failure the stream stays as it was.
            unsafe { SetStdHandle(stream, handle) };
        }
    }

    /// Whether an inherited handle refers to an open file, pipe or console.
    fn is_usable(handle: *mut c_void) -> bool {
        // SAFETY: GetFileType reports FILE_TYPE_UNKNOWN for a null, invalid or
        // stale handle and never dereferences it as a pointer.
        !handle.is_null() && unsafe { GetFileType(handle) } != FILE_TYPE_UNKNOWN
    }
}
