use std::sync::{Mutex, PoisonError, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

use super::unix_pg;

/// Longest wait for a server that is being started at this very moment.
const SPAWN_SETTLE_WAIT: Duration = Duration::from_millis(250);

static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Held for reading from before a server is spawned until it is in [`GROUPS`],
/// so that [`kill_all`] cannot miss it.
static SPAWNING: RwLock<()> = RwLock::new(());

pub(super) fn spawning() -> RwLockReadGuard<'static, ()> {
    SPAWNING.read().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps a process group listed until it is dropped.
pub(super) struct Registration(u32);

impl Registration {
    pub(super) fn new(pgid: u32) -> Self {
        super::lock(&GROUPS).push(pgid);
        Self(pgid)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut groups = super::lock(&GROUPS);
        if let Some(index) = groups.iter().position(|pgid| *pgid == self.0) {
            groups.swap_remove(index);
        }
    }
}

pub(super) fn kill_all() {
    let deadline = Instant::now() + SPAWN_SETTLE_WAIT;
    loop {
        match SPAWNING.try_write() {
            Ok(guard) => {
                // Never released, so no server can start before the exit.
                std::mem::forget(guard);
                break;
            }
            Err(TryLockError::Poisoned(err)) => {
                std::mem::forget(err.into_inner());
                break;
            }
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => break,
        }
    }
    for pgid in super::lock(&GROUPS).iter() {
        unix_pg::signal_process_group(*pgid, unix_pg::SIGKILL);
    }
}
