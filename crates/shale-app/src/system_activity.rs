//! Tells the operating system that Shale is working while a model request or tool runs.
//!
//! Without this, macOS App Nap slows down a hidden Shale window, and a laptop that nobody
//! touches goes to sleep in the middle of a reply. The screen may still turn off.
//!
//! The engine counts its work in [`RunningWork`]. The app holds one system activity while the
//! count is above zero, see [`hold_system_activity_while`]:
//! - macOS: `NSProcessInfo` activity, which prevents both App Nap and idle sleep.
//! - Windows: a system-required power request, listed by `powercfg /requests`.
//! - Linux: the suspend inhibitor of the desktop portal, where the desktop has one.
//!
//! The system ends the activity itself if the process dies.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

/// Reason that system tools such as `pmset -g assertions` show to the user.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const REASON: &str = "Generating response";

/// Counts the replies, Arena columns and other model requests in progress.
#[derive(Debug, Clone, Default)]
pub struct RunningWork(Arc<watch::Sender<usize>>);

impl RunningWork {
    /// Counts one piece of work until the returned guard is dropped, which also happens when
    /// its task fails or is stopped.
    #[must_use]
    pub fn begin(&self) -> RunningWorkGuard {
        self.0.send_modify(|count| *count += 1);
        RunningWorkGuard(self.clone())
    }

    /// Leaves out one piece of work that [`Self::begin`] counted while it waits for the user.
    /// An unanswered question must not keep the computer awake all night.
    #[must_use]
    pub fn wait_for_user(&self) -> WaitingForUserGuard {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
        WaitingForUserGuard(self.clone())
    }

    /// Follows the number of pieces of work in progress.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<usize> {
        self.0.subscribe()
    }
}

/// Keeps one piece of work counted, see [`RunningWork::begin`].
#[derive(Debug)]
pub struct RunningWorkGuard(RunningWork);

impl Drop for RunningWorkGuard {
    fn drop(&mut self) {
        self.0
            .0
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// Keeps one piece of work out of the count, see [`RunningWork::wait_for_user`].
#[derive(Debug)]
pub struct WaitingForUserGuard(RunningWork);

impl Drop for WaitingForUserGuard {
    fn drop(&mut self) {
        self.0.0.send_modify(|count| *count += 1);
    }
}

/// Holds a system activity whenever `running` is above zero. Ends when the engine is gone;
/// dropping the future, as a runtime shutdown does, ends the activity too.
pub async fn hold_system_activity_while(running: watch::Receiver<usize>) {
    hold_while(running, platform::SystemActivity::begin).await;
}

async fn hold_while<F, A>(mut running: watch::Receiver<usize>, mut begin: impl FnMut() -> F)
where
    F: Future<Output = Option<A>>,
{
    while running.wait_for(|count| *count > 0).await.is_ok() {
        // `begin` always runs to its end. Abandoning it halfway could leave an activity that
        // the system has granted but nobody ends.
        let activity = begin().await;
        let idle = running.wait_for(|count| *count == 0).await.is_ok();
        drop(activity);
        if !idle {
            break;
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::ProtocolObject;
    use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

    pub(super) struct SystemActivity(Retained<ProtocolObject<dyn NSObjectProtocol>>);

    // SAFETY: the token is opaque and only ever handed back to `NSProcessInfo`, which Apple
    // documents as thread-safe. Its reference count is atomic, like that of every object.
    unsafe impl Send for SystemActivity {}

    impl SystemActivity {
        pub(super) async fn begin() -> Option<Self> {
            // `UserInitiated` includes `IdleSystemSleepDisabled` but not
            // `IdleDisplaySleepDisabled`, so the screen may turn off.
            Some(autoreleasepool(|_| {
                Self(
                    NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                        NSActivityOptions::UserInitiated,
                        &NSString::from_str(super::REASON),
                    ),
                )
            }))
        }
    }

    impl Drop for SystemActivity {
        fn drop(&mut self) {
            autoreleasepool(|_| {
                // SAFETY: the token comes from `beginActivityWithOptions:reason:` and is ended
                // once, here.
                unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
            });
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::c_void;

    const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
    const POWER_REQUEST_CONTEXT_SIMPLE_STRING: u32 = 1;
    /// `PowerRequestSystemRequired`: no idle sleep, but the display may turn off.
    const POWER_REQUEST_SYSTEM_REQUIRED: i32 = 1;

    /// Win32 `REASON_CONTEXT`. The union's larger member, `Detailed`, sets its size.
    #[repr(C)]
    struct ReasonContext {
        version: u32,
        flags: u32,
        reason: Reason,
    }

    #[repr(C)]
    union Reason {
        simple_string: *mut u16,
        detailed: DetailedReason,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DetailedReason {
        module: *mut c_void,
        string_id: u32,
        string_count: u32,
        strings: *mut *mut u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PowerCreateRequest(context: *const ReasonContext) -> *mut c_void;
        fn PowerSetRequest(request: *mut c_void, request_type: i32) -> i32;
        fn PowerClearRequest(request: *mut c_void, request_type: i32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub(super) struct SystemActivity(*mut c_void);

    // SAFETY: a power request handle belongs to the process, not to a thread.
    unsafe impl Send for SystemActivity {}

    impl SystemActivity {
        pub(super) async fn begin() -> Option<Self> {
            let activity = Self::create();
            if activity.is_none() {
                tracing::debug!(
                    error = %std::io::Error::last_os_error(),
                    "Windows did not accept the power request"
                );
            }
            activity
        }

        fn create() -> Option<Self> {
            let mut reason: Vec<u16> = super::REASON.encode_utf16().chain([0]).collect();
            let context = ReasonContext {
                version: POWER_REQUEST_CONTEXT_VERSION,
                flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                reason: Reason {
                    simple_string: reason.as_mut_ptr(),
                },
            };
            // SAFETY: `context` has the layout of `REASON_CONTEXT`, and the zero-terminated
            // string it points to outlives the call, which copies it.
            let handle = unsafe { PowerCreateRequest(&raw const context) };
            // Failure is `INVALID_HANDLE_VALUE`, which is -1.
            if handle.is_null() || handle.addr() == usize::MAX {
                return None;
            }
            let activity = Self(handle);
            // SAFETY: `handle` is the open power request created above.
            (unsafe { PowerSetRequest(handle, POWER_REQUEST_SYSTEM_REQUIRED) } != 0)
                .then_some(activity)
        }
    }

    impl Drop for SystemActivity {
        fn drop(&mut self) {
            // SAFETY: the handle is open and is not used after this. Clearing a request that
            // was not set only returns an error.
            unsafe {
                PowerClearRequest(self.0, POWER_REQUEST_SYSTEM_REQUIRED);
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;
    use std::time::Duration;

    use ashpd::zbus;
    use ashpd::zbus::zvariant::{OwnedObjectPath, Value};

    const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
    const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
    const INHIBIT_INTERFACE: &str = "org.freedesktop.portal.Inhibit";
    const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
    /// `Suspend`, without `Idle` (8), which would also keep the screen on.
    const INHIBIT_SUSPEND: u32 = 4;
    const PORTAL_TIMEOUT: Duration = Duration::from_secs(30);

    /// An inhibitor of the desktop portal. It has its own bus connection, because the portal
    /// also ends the inhibitors of a client that disconnects.
    pub(super) struct SystemActivity {
        connection: zbus::Connection,
        request: OwnedObjectPath,
    }

    impl SystemActivity {
        pub(super) async fn begin() -> Option<Self> {
            let result = async {
                let connection = zbus::Connection::session().await?;
                Self::begin_on(connection).await
            };
            match tokio::time::timeout(PORTAL_TIMEOUT, result).await {
                Ok(Ok(activity)) => Some(activity),
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "the desktop portal cannot prevent sleep");
                    None
                }
                Err(_) => {
                    tracing::debug!("the desktop portal did not answer the request to stay awake");
                    None
                }
            }
        }

        /// Calls the portal directly. `ashpd`'s wrapper would wait for a `Response` signal,
        /// and without one the inhibitor could never be ended.
        pub(super) async fn begin_on(connection: zbus::Connection) -> zbus::Result<Self> {
            let parent_window = "";
            let options = HashMap::from([("reason", Value::from(super::REASON))]);
            let request = connection
                .call_method(
                    Some(PORTAL_BUS_NAME),
                    PORTAL_PATH,
                    Some(INHIBIT_INTERFACE),
                    "Inhibit",
                    &(parent_window, INHIBIT_SUSPEND, options),
                )
                .await?
                .body()
                .deserialize::<OwnedObjectPath>()?;
            Ok(Self {
                connection,
                request,
            })
        }
    }

    impl Drop for SystemActivity {
        fn drop(&mut self) {
            // Without a runtime the app is quitting, which closes the connection anyway.
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let connection = self.connection.clone();
            let request = self.request.clone();
            runtime.spawn(async move {
                let closed = connection
                    .call_method(
                        Some(PORTAL_BUS_NAME),
                        &request,
                        Some(REQUEST_INTERFACE),
                        "Close",
                        &(),
                    )
                    .await;
                if let Err(err) = closed {
                    tracing::debug!(error = %err, "failed to end the portal's inhibitor");
                }
                let _ = connection.close().await;
            });
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    pub(super) struct SystemActivity;

    impl SystemActivity {
        pub(super) async fn begin() -> Option<Self> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    /// Stands in for a system activity and counts those held.
    struct FakeActivity(Arc<AtomicUsize>);

    impl Drop for FakeActivity {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    #[tokio::test]
    async fn one_activity_is_held_only_while_something_runs() {
        let work = RunningWork::default();
        let held = Arc::new(AtomicUsize::new(0));
        let begun = Arc::new(AtomicUsize::new(0));
        let (held_by_task, begun_by_task) = (Arc::clone(&held), Arc::clone(&begun));
        let task = tokio::spawn(hold_while(work.subscribe(), move || {
            held_by_task.fetch_add(1, Ordering::SeqCst);
            begun_by_task.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Some(FakeActivity(Arc::clone(&held_by_task))))
        }));

        let first = work.begin();
        let second = work.begin();
        wait_until("work holds an activity", || {
            held.load(Ordering::SeqCst) == 1
        })
        .await;
        drop(first);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(begun.load(Ordering::SeqCst), 1);

        // Waiting for the user ends it, and the answer starts it again.
        let waiting = work.wait_for_user();
        wait_until("waiting releases it", || held.load(Ordering::SeqCst) == 0).await;
        drop(waiting);
        wait_until("the answer resumes it", || held.load(Ordering::SeqCst) == 1).await;

        // A task that is stopped or panics drops its guard as well.
        let stopped = tokio::spawn(async move {
            let _second = second;
            std::future::pending::<()>().await;
        });
        stopped.abort();
        wait_until("stopping releases it", || held.load(Ordering::SeqCst) == 0).await;

        // Quitting drops the task that holds the activity.
        let _third = work.begin();
        wait_until("new work holds one", || held.load(Ordering::SeqCst) == 1).await;
        task.abort();
        wait_until("quitting releases it", || held.load(Ordering::SeqCst) == 0).await;
    }

    /// Kinds of power assertion that macOS lists for this process with [`REASON`].
    #[cfg(target_os = "macos")]
    fn listed_assertions() -> Vec<String> {
        let output = std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "assertions"])
            .output()
            .expect("run pmset");
        let own_pid = format!("pid {}(", std::process::id());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains(&own_pid) && line.contains(REASON))
            .map(str::to_owned)
            .collect()
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_lists_the_activity_until_it_ends_and_lets_the_screen_sleep() {
        let activity = platform::SystemActivity::begin().await;
        wait_until("pmset lists the activity", || {
            listed_assertions()
                .iter()
                .any(|line| line.contains("PreventUserIdleSystemSleep"))
        })
        .await;
        assert!(
            !listed_assertions()
                .iter()
                .any(|line| line.contains("DisplaySleep"))
        );
        drop(activity);
        wait_until("pmset no longer lists it", || {
            listed_assertions().is_empty()
        })
        .await;
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_accepts_the_power_request() {
        assert!(platform::SystemActivity::begin().await.is_some());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_portal_inhibitor_blocks_suspend_only_and_is_closed() {
        use std::collections::HashMap;

        use ashpd::zbus;
        use ashpd::zbus::zvariant::{ObjectPath, OwnedValue};
        use futures::StreamExt as _;

        const REQUEST: &str = "/org/freedesktop/portal/desktop/request/1_99/shale";
        let (client, server) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let portal = tokio::spawn(async move {
            let mut messages = zbus::connection::Builder::async_io_unix_stream(server)
                .server(zbus::Guid::generate())
                .expect("server guid")
                .p2p()
                .build_message_stream()
                .await
                .expect("portal side");
            let bus = zbus::Connection::from(&messages);
            let mut flags = None;
            while let Some(Ok(message)) = messages.next().await {
                let header = message.header();
                match header.member().map(|member| member.as_str()) {
                    Some("Inhibit") => {
                        let (_, requested, _): (String, u32, HashMap<String, OwnedValue>) =
                            message.body().deserialize().expect("inhibit arguments");
                        flags = Some(requested);
                        let request = ObjectPath::try_from(REQUEST).expect("request path");
                        bus.reply(&header, &request).await.expect("reply");
                    }
                    Some("Close") => {
                        let closed = header.path().map(|path| path.as_str().to_owned());
                        bus.reply(&header, &()).await.expect("reply");
                        return (flags, closed);
                    }
                    _ => {}
                }
            }
            (flags, None)
        });
        let connection = zbus::connection::Builder::async_io_unix_stream(client)
            .p2p()
            .build()
            .await
            .expect("client side");
        let activity = platform::SystemActivity::begin_on(connection)
            .await
            .expect("portal grants the request");
        assert!(!portal.is_finished());
        drop(activity);
        let (flags, closed) = tokio::time::timeout(Duration::from_secs(10), portal)
            .await
            .expect("the inhibitor is closed")
            .expect("portal task");
        assert_eq!(flags, Some(4), "only suspend is inhibited");
        assert_eq!(closed.as_deref(), Some(REQUEST));
    }
}
