//! Resolves which display should host the floating Quick Ask panel.
//!
//! Uses the display containing the OS pointer when available (macOS CoreGraphics
//! and Windows Win32), falling back to the active window's display and finally
//! the primary display.

use gpui_kit::{App, DisplayId};

/// Picks the display for Quick Ask from candidate IDs and the currently active displays.
///
/// Prefers `cursor_display` when connected, then `active_window_display` when
/// connected, then `primary_display`.
pub(crate) fn resolve_display_id(
    cursor_display: Option<DisplayId>,
    active_window_display: Option<DisplayId>,
    available_displays: &[DisplayId],
    primary_display: Option<DisplayId>,
) -> Option<DisplayId> {
    cursor_display
        .filter(|id| available_displays.contains(id))
        .or_else(|| active_window_display.filter(|id| available_displays.contains(id)))
        .or(primary_display)
}

/// Returns the display ID that holds the current pointer, falling back to the
/// active window's display and then the primary display.
pub(crate) fn cursor_display_id(cx: &mut App) -> Option<DisplayId> {
    let cursor_display = platform_cursor_display_id();
    let active_window_display = cx.active_window().and_then(|handle| {
        handle
            .update(cx, |_, window, cx| window.display(cx).map(|d| d.id()))
            .ok()
            .flatten()
    });
    let available: Vec<DisplayId> = cx.displays().into_iter().map(|d| d.id()).collect();
    let primary = cx.primary_display().map(|d| d.id());
    resolve_display_id(cursor_display, active_window_display, &available, primary)
}

/// Queries the OS for the display currently containing the pointer.
#[cfg(target_os = "macos")]
fn platform_cursor_display_id() -> Option<DisplayId> {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code)] // Fields are populated and consumed by CoreGraphics FFI.
    struct CgPoint {
        x: f64,
        y: f64,
    }

    type CgDirectDisplayId = u32;
    type CgError = i32;
    type CgEventRef = *mut c_void;
    type CgEventSourceRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: CgEventSourceRef) -> CgEventRef;
        fn CGEventGetLocation(event: CgEventRef) -> CgPoint;
        fn CGGetDisplaysWithPoint(
            point: CgPoint,
            max_displays: u32,
            displays: *mut CgDirectDisplayId,
            matching_display_count: *mut u32,
        ) -> CgError;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    struct OwnedCgEvent(CgEventRef);

    impl Drop for OwnedCgEvent {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a non-null owned reference returned by `CGEventCreate`.
                unsafe { CFRelease(self.0.cast_const()) };
            }
        }
    }

    // SAFETY: Passing a null source requests a synthetic event initialized with the
    // current pointer location in global Quartz display coordinates.
    let event = OwnedCgEvent(unsafe { CGEventCreate(ptr::null()) });
    if event.0.is_null() {
        return None;
    }
    // SAFETY: `event.0` was just checked non-null and remains owned by `event`.
    let point = unsafe { CGEventGetLocation(event.0) };

    let mut display_id: CgDirectDisplayId = 0;
    let mut count: u32 = 0;
    // SAFETY: `display_id` and `count` point to valid initialized stack storage, and
    // `max_displays` is 1 so Quartz writes at most one `CgDirectDisplayId`.
    let err = unsafe { CGGetDisplaysWithPoint(point, 1, &mut display_id, &mut count) };
    (err == 0 && count == 1).then(|| DisplayId::new(u64::from(display_id)))
}

/// Queries the OS for the monitor currently containing the pointer.
#[cfg(target_os = "windows")]
fn platform_cursor_display_id() -> Option<DisplayId> {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    #[allow(dead_code)] // Fields are populated and consumed by Win32 FFI.
    struct WinPoint {
        x: i32,
        y: i32,
    }

    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorPos(point: *mut WinPoint) -> i32;
        fn MonitorFromPoint(point: WinPoint, flags: u32) -> *mut c_void;
    }

    let mut point = WinPoint::default();
    // SAFETY: `point` is a valid, properly aligned writable `POINT` on the stack.
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return None;
    }
    // SAFETY: `point` is a plain value struct initialized by `GetCursorPos` and
    // `MONITOR_DEFAULTTONEAREST` is a valid Win32 flag constant.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    (!monitor.is_null()).then(|| DisplayId::new(monitor as usize as u64))
}

/// Linux has no portable global cursor query on Wayland, and X11 exposes a single
/// root screen spanning all monitors in GPUI.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_cursor_display_id() -> Option<DisplayId> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_cursor_display_when_connected() {
        let d1 = DisplayId::new(1);
        let d2 = DisplayId::new(2);
        assert_eq!(
            resolve_display_id(Some(d2), Some(d1), &[d1, d2], Some(d1)),
            Some(d2)
        );
    }

    #[test]
    fn falls_back_to_active_window_display_when_cursor_display_missing_or_stale() {
        let d1 = DisplayId::new(1);
        let d2 = DisplayId::new(2);
        let stale = DisplayId::new(99);
        assert_eq!(
            resolve_display_id(None, Some(d2), &[d1, d2], Some(d1)),
            Some(d2)
        );
        assert_eq!(
            resolve_display_id(Some(stale), Some(d2), &[d1, d2], Some(d1)),
            Some(d2)
        );
    }

    #[test]
    fn falls_back_to_primary_display_when_cursor_and_active_unavailable() {
        let d1 = DisplayId::new(1);
        let stale = DisplayId::new(99);
        assert_eq!(resolve_display_id(None, None, &[d1], Some(d1)), Some(d1));
        assert_eq!(
            resolve_display_id(Some(stale), Some(stale), &[d1], Some(d1)),
            Some(d1)
        );
        assert_eq!(resolve_display_id(None, None, &[], None), None);
    }
}
