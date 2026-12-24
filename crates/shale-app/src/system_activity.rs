//! Tells the operating system that Shale is working while a model request or tool runs.
//!
//! Without this, macOS App Nap slows down a hidden Shale window, and a laptop that nobody
//! touches goes to sleep in the middle of a reply. The screen may still turn off.
//!
//! The engine reports its work to [`RunningWork`]. The app holds one system activity while some
//! of it keeps the computer awake, see [`hold_system_activity_while`]:
//! - macOS: `NSProcessInfo` activity, which prevents both App Nap and idle sleep.
//! - Windows: a system-required power request, listed by `powercfg /requests`.
//! - Linux: the suspend inhibitor of the desktop portal, where the desktop has one.
//!
//! A server that only keeps the connection open, or a model that never stops, must not keep a
//! laptop awake all night. A reply therefore counts only while data arrives, and not without
//! end, see [`SILENCE_LIMIT`] and [`TOTAL_LIMIT`]. The reply itself goes on.
//!
//! The system ends the activity itself if the process dies.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use shale_providers::PartStream;
use tokio::sync::watch;
use tokio::time::Instant;

/// Reason that system tools such as `pmset -g assertions` show to the user.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const REASON: &str = "Generating response";

/// A reply for which no data came for this long stops keeping the computer awake, until data
/// comes again. Keep-alive messages of the server are not data.
const SILENCE_LIMIT: Duration = Duration::from_secs(2 * 60);

/// A reply keeps the computer awake for no longer than this in total, with all its tool calls
/// but without the time it waited for the user.
const TOTAL_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Tracks the replies, Arena columns and other model requests in progress.
#[derive(Debug, Clone)]
pub struct RunningWork(Arc<watch::Sender<WorkInProgress>>);

impl Default for RunningWork {
    fn default() -> Self {
        Self::with_limits(SILENCE_LIMIT, TOTAL_LIMIT)
    }
}

impl RunningWork {
    fn with_limits(silence_limit: Duration, total_limit: Duration) -> Self {
        Self(Arc::new(watch::Sender::new(WorkInProgress {
            silence_limit,
            total_limit,
            next_id: 0,
            pieces: HashMap::new(),
        })))
    }

    /// Counts one piece of work until the returned guard is dropped, which also happens when
    /// its task fails or is stopped.
    #[must_use]
    pub fn begin(&self) -> RunningWorkGuard {
        let mut id = 0;
        self.0.send_modify(|work| {
            let now = Instant::now();
            id = work.next_id;
            work.next_id += 1;
            work.pieces.insert(
                id,
                Piece {
                    began: now,
                    last_data: now,
                    phase: Phase::Receiving,
                },
            );
        });
        RunningWorkGuard {
            work: self.clone(),
            id,
        }
    }

    /// Follows the work in progress. The receiver is not told when a time limit passes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<WorkInProgress> {
        self.0.subscribe()
    }

    fn data_arrived(&self, id: u64) {
        // Called for every part of a reply, so receivers only hear about it if it matters.
        self.0
            .send_if_modified(|work| work.data_arrived(id, Instant::now()));
    }

    fn enter(&self, id: u64, phase: Phase) {
        self.0
            .send_modify(|work| work.enter(id, phase, Instant::now()));
    }
}

/// The work that [`RunningWork`] tracks at one moment.
#[derive(Debug)]
pub struct WorkInProgress {
    silence_limit: Duration,
    total_limit: Duration,
    next_id: u64,
    pieces: HashMap<u64, Piece>,
}

impl WorkInProgress {
    /// Number of pieces of work that keep the computer awake now.
    #[must_use]
    pub fn awake_count(&self) -> usize {
        self.awake_count_at(Instant::now())
    }

    fn awake_count_at(&self, now: Instant) -> usize {
        self.pieces
            .values()
            .filter(|piece| self.is_awake(piece, now))
            .count()
    }

    /// When the computer may sleep unless something changes. `None` if it may already.
    fn awake_until(&self, now: Instant) -> Option<Instant> {
        self.pieces
            .values()
            .filter_map(|piece| self.piece_awake_until(piece))
            .max()
            .filter(|until| *until > now)
    }

    fn piece_awake_until(&self, piece: &Piece) -> Option<Instant> {
        let total = piece.began + self.total_limit;
        match piece.phase {
            Phase::Receiving => Some(total.min(piece.last_data + self.silence_limit)),
            // A tool reports nothing until it is done. `shale-mcp` limits how long it runs.
            Phase::RunningTool => Some(total),
            Phase::WaitingForUser { .. } => None,
        }
    }

    fn is_awake(&self, piece: &Piece, now: Instant) -> bool {
        self.piece_awake_until(piece)
            .is_some_and(|until| until > now)
    }

    /// Returns whether the piece of work keeps the computer awake again after a silence.
    fn data_arrived(&mut self, id: u64, now: Instant) -> bool {
        let Some(mut piece) = self.pieces.get(&id).copied() else {
            return false;
        };
        let was_awake = self.is_awake(&piece, now);
        piece.last_data = now;
        self.pieces.insert(id, piece);
        !was_awake && self.is_awake(&piece, now)
    }

    fn enter(&mut self, id: u64, phase: Phase, now: Instant) {
        if let Some(piece) = self.pieces.get_mut(&id) {
            if let Phase::WaitingForUser { since } = piece.phase {
                piece.began += now.saturating_duration_since(since);
            }
            piece.last_data = now;
            piece.phase = phase;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Piece {
    /// Start of the time that counts for the total limit. Moves on by every wait for the user.
    began: Instant,
    last_data: Instant,
    phase: Phase,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Receiving,
    RunningTool,
    /// An unanswered question must not keep the computer awake all night.
    WaitingForUser {
        since: Instant,
    },
}

/// Keeps one piece of work counted, see [`RunningWork::begin`].
#[derive(Debug)]
pub struct RunningWorkGuard {
    work: RunningWork,
    id: u64,
}

impl RunningWorkGuard {
    /// Passes `parts` on and notes when each one arrives. Keep-alive messages are not parts.
    #[must_use]
    pub fn note_data_from(&self, parts: PartStream) -> PartStream {
        let work = self.work.clone();
        let id = self.id;
        Box::pin(parts.inspect(move |part| {
            if part.is_ok() {
                work.data_arrived(id);
            }
        }))
    }

    /// Marks a tool call until the returned guard is dropped. With `asks_user` it waits for an
    /// answer first and does not count until [`ToolCallGuard::started`].
    #[must_use]
    pub fn tool_call(&self, asks_user: bool) -> ToolCallGuard<'_> {
        let phase = if asks_user {
            Phase::WaitingForUser {
                since: Instant::now(),
            }
        } else {
            Phase::RunningTool
        };
        self.work.enter(self.id, phase);
        ToolCallGuard(self)
    }
}

impl Drop for RunningWorkGuard {
    fn drop(&mut self) {
        self.work.0.send_modify(|work| {
            work.pieces.remove(&self.id);
        });
    }
}

/// Marks a tool call of a reply, see [`RunningWorkGuard::tool_call`].
#[derive(Debug)]
pub struct ToolCallGuard<'a>(&'a RunningWorkGuard);

impl ToolCallGuard<'_> {
    /// The user has allowed the call and the tool runs now.
    pub fn started(&self) {
        self.0.work.enter(self.0.id, Phase::RunningTool);
    }
}

impl Drop for ToolCallGuard<'_> {
    fn drop(&mut self) {
        self.0.work.enter(self.0.id, Phase::Receiving);
    }
}

/// Holds a system activity whenever `running` has work that keeps the computer awake. Ends
/// when the engine is gone; dropping the future, as a runtime shutdown does, ends the activity
/// too.
pub async fn hold_system_activity_while(running: watch::Receiver<WorkInProgress>) {
    hold_while(running, platform::SystemActivity::begin).await;
}

async fn hold_while<F, A>(
    mut running: watch::Receiver<WorkInProgress>,
    mut begin: impl FnMut() -> F,
) where
    F: Future<Output = Option<A>>,
{
    while running
        .wait_for(|work| work.awake_count() > 0)
        .await
        .is_ok()
    {
        // `begin` always runs to its end. Abandoning it halfway could leave an activity that
        // the system has granted but nobody ends.
        let activity = begin().await;
        let engine_is_alive = wait_until_asleep(&mut running).await;
        drop(activity);
        if !engine_is_alive {
            break;
        }
    }
}

/// Waits until no work keeps the computer awake. Returns `false` if the engine is gone.
async fn wait_until_asleep(running: &mut watch::Receiver<WorkInProgress>) -> bool {
    loop {
        // Data that arrives moves this time without a notification, so it is read again then.
        let awake_until = running.borrow_and_update().awake_until(Instant::now());
        let Some(awake_until) = awake_until else {
            return true;
        };
        tokio::select! {
            changed = running.changed() => {
                if changed.is_err() {
                    return false;
                }
            }
            () = tokio::time::sleep_until(awake_until) => {}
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
    /// Closing the connection ends the inhibitor as well, so a slow answer is not worth more.
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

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
                let close = connection.call_method(
                    Some(PORTAL_BUS_NAME),
                    &request,
                    Some(REQUEST_INTERFACE),
                    "Close",
                    &(),
                );
                match tokio::time::timeout(CLOSE_TIMEOUT, close).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::debug!(error = %err, "failed to end the portal's inhibitor");
                    }
                    Err(_) => {
                        tracing::debug!("the desktop portal did not answer the request to close");
                    }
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
        let tool_call = second.tool_call(true);
        wait_until("waiting releases it", || held.load(Ordering::SeqCst) == 0).await;
        tool_call.started();
        wait_until("the answer resumes it", || held.load(Ordering::SeqCst) == 1).await;

        drop(tool_call);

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

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_reply_counts_only_while_data_arrives_and_for_half_an_hour() {
        let work = RunningWork::default();
        let reply = work.begin();
        let start = work.0.borrow().pieces[&reply.id].began;
        work.0.send_modify(|state| {
            assert_eq!(state.awake_count_at(start + MINUTE), 1);
            assert_eq!(state.awake_count_at(start + 2 * MINUTE), 0);

            // Text after a silence takes it again, and more text soon after is no news.
            assert!(state.data_arrived(reply.id, start + 5 * MINUTE));
            assert!(!state.data_arrived(reply.id, start + 6 * MINUTE));
            assert_eq!(state.awake_count_at(start + 7 * MINUTE), 1);
            assert_eq!(state.awake_count_at(start + 8 * MINUTE), 0);

            // A model that never stops lets go for good after the total limit.
            for minute in 6..60 {
                state.data_arrived(reply.id, start + minute * MINUTE);
                let expected = usize::from(minute < 30);
                assert_eq!(state.awake_count_at(start + minute * MINUTE), expected);
            }
        });
    }

    #[test]
    fn a_running_tool_may_be_silent_and_waiting_for_the_user_takes_no_time() {
        let work = RunningWork::default();
        let reply = work.begin();
        let start = work.0.borrow().pieces[&reply.id].began;
        work.0.send_modify(|state| {
            let id = reply.id;
            let since = start + MINUTE;
            state.enter(id, Phase::WaitingForUser { since }, since);
            assert_eq!(state.awake_count_at(since), 0);

            // The user answers after an hour. One minute of the reply was used before that.
            let answered = since + 60 * MINUTE;
            state.enter(id, Phase::RunningTool, answered);
            assert_eq!(state.awake_count_at(answered + 9 * MINUTE), 1);
            assert_eq!(state.awake_count_at(answered + 29 * MINUTE), 0);

            state.enter(id, Phase::Receiving, answered + 9 * MINUTE);
            assert_eq!(state.awake_count_at(answered + 10 * MINUTE), 1);
            assert_eq!(state.awake_count_at(answered + 11 * MINUTE), 0);
        });
    }

    #[tokio::test]
    async fn silence_releases_the_activity_and_new_text_takes_it_again() {
        use shale_providers::StreamPart;

        let work = RunningWork::with_limits(Duration::from_millis(300), MINUTE);
        let held = Arc::new(AtomicUsize::new(0));
        let begun = Arc::new(AtomicUsize::new(0));
        let (held_by_task, begun_by_task) = (Arc::clone(&held), Arc::clone(&begun));
        let task = tokio::spawn(hold_while(work.subscribe(), move || {
            held_by_task.fetch_add(1, Ordering::SeqCst);
            begun_by_task.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Some(FakeActivity(Arc::clone(&held_by_task))))
        }));
        let reply = work.begin();
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        let mut parts = reply.note_data_from(Box::pin(receiver));
        wait_until("the reply holds one", || begun.load(Ordering::SeqCst) == 1).await;
        wait_until("silence releases it", || held.load(Ordering::SeqCst) == 0).await;

        sender
            .unbounded_send(Ok(StreamPart::Text("more".into())))
            .expect("the reply still listens");
        assert!(parts.next().await.is_some());
        wait_until("text takes it again", || begun.load(Ordering::SeqCst) == 2).await;
        wait_until("silence releases it", || held.load(Ordering::SeqCst) == 0).await;
        task.abort();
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
        inhibit_and_release(true).await;
    }

    /// The fake portal's task ends only when the connection does, which releases the inhibitor.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_connection_is_closed_even_if_the_portal_does_not_answer() {
        inhibit_and_release(false).await;
    }

    #[cfg(target_os = "linux")]
    async fn inhibit_and_release(portal_answers_close: bool) {
        use ashpd::zbus;
        use ashpd::zbus::zvariant::{ObjectPath, OwnedValue};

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
            let mut closed = None;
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
                        closed = header.path().map(|path| path.as_str().to_owned());
                        if portal_answers_close {
                            bus.reply(&header, &()).await.expect("reply");
                            break;
                        }
                    }
                    _ => {}
                }
            }
            (flags, closed)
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
        let (flags, closed) = tokio::time::timeout(Duration::from_secs(30), portal)
            .await
            .expect("the inhibitor is closed")
            .expect("portal task");
        assert_eq!(flags, Some(4), "only suspend is inhibited");
        assert_eq!(closed.as_deref(), Some(REQUEST));
    }
}
