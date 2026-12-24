//! Command channel routing Quick Ask hotkey requests from the engine to the
//! single [`DeferredHotkeyDaemon`](super::DeferredHotkeyDaemon) owned by the UI.
//!
//! The engine runs on Tokio workers, but the daemon must be driven from
//! wherever its backend allows (the main thread for macOS Carbon). The engine
//! therefore never touches the daemon: it queues a [`HotkeyRequest`] and awaits
//! the resulting status, while the app drains the receiver on a safe thread.

use shale_core::GlobalHotkeyStatus;
use tokio::sync::{mpsc, oneshot};

/// Requests that can wait for the daemon. The engine sends one at a time and awaits the
/// reply, so more than one only waits if a caller gave up on its reply.
const HOTKEY_REQUEST_CAPACITY: usize = 8;

/// Operation the engine asks the global hotkey daemon to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyCommand {
    /// Bind the Quick Ask shortcut to a new accelerator string.
    RebindQuickAsk { shortcut: String },
    /// Report current status, retrying the configured shortcut if it is not bound.
    RefreshStatus,
}

/// The daemon's answer to a [`HotkeyCommand`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyReply {
    /// Resulting status, for the Settings diagnostics.
    pub status: GlobalHotkeyStatus,
    /// Whether the shortcut of a [`HotkeyCommand::RebindQuickAsk`] was accepted
    /// and may be saved for the next start. Always `false` for a refresh.
    pub accepted_rebind: bool,
}

/// A queued [`HotkeyCommand`] together with its reply channel.
///
/// Dropping a request without handling it resolves the caller with `None`.
#[derive(Debug)]
pub struct HotkeyRequest {
    pub(super) command: HotkeyCommand,
    pub(super) reply: oneshot::Sender<HotkeyReply>,
}

/// Cloneable, non-blocking sender half of the hotkey request channel.
#[derive(Debug, Clone)]
pub struct HotkeyRequestSender {
    tx: mpsc::Sender<HotkeyRequest>,
}

impl HotkeyRequestSender {
    /// Creates a connected sender and receiver pair.
    #[must_use]
    pub fn channel() -> (Self, mpsc::Receiver<HotkeyRequest>) {
        let (tx, rx) = mpsc::channel(HOTKEY_REQUEST_CAPACITY);
        (Self { tx }, rx)
    }

    /// Queues `command` and awaits the daemon's reply, or returns `None` if the
    /// receiver was dropped before the request was handled.
    pub async fn request(&self, command: HotkeyCommand) -> Option<HotkeyReply> {
        let (reply, response) = oneshot::channel();
        self.tx.send(HotkeyRequest { command, reply }).await.ok()?;
        response.await.ok()
    }
}
