//! Writes an import in many short transactions, so that everything else that saves
//! something, such as a running reply, waits only for a moment.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension as _, Transaction, params};
use shale_core::{ConversationId, Message};

use crate::db::Store;
use crate::error::StoreResult;
use crate::repo::insert_message_without_spend_tx;

/// Time after which a step ends and others get their turn.
const STEP_TIME: Duration = Duration::from_millis(25);

/// Bytes after which a step ends, because writing them at its end takes time as well.
const STEP_BYTES: usize = 4 * 1024 * 1024;

/// The database stays free for this long. A lock that is released and taken again at once
/// would leave a waiting writer without a turn, and another process only looks for a free
/// database every few milliseconds.
const PAUSE: Duration = Duration::from_millis(5);

/// Index pages that one step of [`merge_search_index`] writes.
const MERGED_PAGES: i64 = 256;

pub(super) struct Steps<'a> {
    store: &'a Store,
    check: &'a dyn Fn() -> StoreResult<()>,
    /// For how long the database was locked since the last pause.
    locked: Cell<Duration>,
}

impl<'a> Steps<'a> {
    /// `check` runs before each step and can stop it.
    pub(super) fn new(store: &'a Store, check: &'a dyn Fn() -> StoreResult<()>) -> Self {
        Self {
            store,
            check,
            locked: Cell::new(Duration::ZERO),
        }
    }

    /// Runs `write` in a transaction of its own, and then lets others write if it is time.
    pub(super) fn run<T>(
        &self,
        write: impl FnOnce(&Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        (self.check)()?;
        let mut started = None;
        let result = self.store.with_tx(|tx| {
            started = Some(Instant::now());
            write(tx)
        });
        let locked = self.locked.get() + started.map_or(Duration::ZERO, |start| start.elapsed());
        if locked >= STEP_TIME {
            std::thread::sleep(PAUSE);
            self.locked.set(Duration::ZERO);
        } else {
            self.locked.set(locked);
        }
        result
    }
}

/// Inserts at least one and at most as many messages as fit into a step that began at
/// `started`. Returns how many. An import never adds to the spending here, see
/// [`crate::importers::persist_tree_tx`].
pub(super) fn insert_some_messages(
    tx: &Transaction<'_>,
    started: Instant,
    messages: &mut std::vec::IntoIter<Message>,
) -> StoreResult<u64> {
    let (mut inserted, mut bytes) = (0, 0);
    for message in messages.by_ref() {
        insert_message_without_spend_tx(tx, &message)?;
        inserted += 1;
        bytes += message.content.len();
        bytes += message
            .attachments
            .iter()
            .filter_map(|attachment| attachment.data_base64.as_ref())
            .map(String::len)
            .sum::<usize>();
        if bytes >= STEP_BYTES || started.elapsed() >= STEP_TIME {
            break;
        }
    }
    Ok(inserted)
}

/// Which message a stored chat shows last, and when it was changed.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ChatPosition {
    active_leaf: Option<String>,
    updated_at: i64,
}

impl ChatPosition {
    /// Returns `None` if there is no such chat.
    pub(super) fn load(tx: &Transaction<'_>, id: ConversationId) -> StoreResult<Option<Self>> {
        Ok(tx
            .query_row(
                "SELECT active_leaf, updated_at FROM conversations WHERE id = ?1",
                params![id.to_string()],
                |row| {
                    Ok(Self {
                        active_leaf: row.get(0)?,
                        updated_at: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// The position of a new chat that is not complete. It is older than any real one, so
    /// that importing the file again after a crash completes this as well.
    pub(super) const UNFINISHED: Self = Self {
        active_leaf: None,
        updated_at: 0,
    };

    /// Moves chat `id` to this position if it is still at `from`. The user can have
    /// continued it since.
    pub(super) fn replace(
        &self,
        tx: &Transaction<'_>,
        id: ConversationId,
        from: &Self,
    ) -> StoreResult<()> {
        tx.execute(
            "UPDATE conversations SET active_leaf = ?2, updated_at = ?3
             WHERE id = ?1 AND active_leaf IS ?4 AND updated_at = ?5",
            params![
                id.to_string(),
                self.active_leaf,
                self.updated_at,
                from.active_leaf,
                from.updated_at
            ],
        )?;
        Ok(())
    }
}

/// Makes the search index as compact as [`Store::optimize_fts`] does, but in steps. The
/// index works without this, so an error is only logged and `cancel` only ends it early.
pub(super) fn merge_search_index(store: &Store, cancel: &AtomicBool) {
    let steps = Steps::new(store, &|| Ok(()));
    for fts_table in ["messages_fts", "conversations_fts"] {
        let merge_sql = format!("INSERT INTO {fts_table}({fts_table}, rank) VALUES('merge', ?1)");
        // A negative number starts the merge of the whole index, positive ones continue it.
        let mut pages = -MERGED_PAGES;
        while !cancel.load(Ordering::Acquire) {
            let changes = steps.run(|tx| {
                let before = tx.total_changes();
                tx.execute(&merge_sql, params![pages])?;
                Ok(tx.total_changes() - before)
            });
            match changes {
                // SQLite's sign that nothing is left to merge.
                Ok(changes) if changes < 2 => break,
                Ok(_) => pages = MERGED_PAGES,
                Err(error) => {
                    tracing::warn!(error = %error, "could not optimize the search index after an import");
                    return;
                }
            }
        }
    }
}
