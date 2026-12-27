//! Opt-in, end-to-end encrypted sync between a user's own devices.
//!
//! Every device appends small encrypted segments to its own directory on a
//! target the user owns and reads the segments of the others. There is no
//! server and no shared mutable file. See `docs/SYNC.md` for the design and
//! [`log`] for the rules of the change log.
//!
//! Sync is off until [`Store::enable_sync`] is called. Everything here blocks
//! on disk and SQLite, so callers must use a background worker.

mod apply;
mod capture;
mod error;
mod log;
mod records;
mod state;
mod target;
mod vault;

#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod newer_data_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::params;
use shale_core::{ConversationId, SecretKey};

pub use error::SyncError;
pub use vault::MIN_PASSPHRASE_CHARS;

use self::apply::{
    ApplyOutcome, Changes, Wanted, apply_segment, complete_conversation, complete_records,
    settle_losers, wanted_content, wanted_records,
};
use self::capture::{capture_changes, changed_keys};
use self::log::{
    FileRef, MissingFile, Segment, forget_missing, give_up, missing_files, newest_files,
    note_missing,
};
pub(crate) use self::records::accept_reset_preferences;
pub(crate) use self::state::DEFERRED_FOLDER_PARENTS_SETTING_KEY;
use self::state::{
    OutboxFile, SyncProfile, applied_files, begin_new_log, clear_state, incomplete_conversations,
    joining_time, load_profile, mark_sent, newest_sent_file, pending_files, refetch_lost_rows,
    save_profile, sealed_file,
};
use self::target::{FolderTarget, ROOT_DIR, SegmentListing, SyncTarget, segment_name};
use self::vault::{Vault, VaultManifest, blob_id};
use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{from_micros, parse_id};

/// `app_settings` key holding the serialized [`shale_core::AppPreferences`].
pub const PREFERENCES_SETTING_KEY: &str = "ui.preferences.v1";

/// `app_settings` key keeping the most recent preferences that could not be fully read,
/// copied verbatim just before they were replaced.
pub const UNREADABLE_PREFERENCES_BACKUP_KEY: &str = "ui.preferences.v1.unreadable";

/// Keychain account of the derived sync key.
pub const SYNC_KEY_ACCOUNT: &str = "sync:key";

/// Format version of a segment. Bump it for anything an older build would
/// misread; older builds then stop at that segment and ask for an update.
const SEGMENT_VERSION: u32 = 1;

const MANIFEST_NAME: &str = "vault.json";

/// How often one segment may be retried because the user edited a record in it
/// between capture and apply. The next run continues where this one stopped.
const MAX_CAPTURE_RETRIES: usize = 3;

/// How many unreadable files of one log are looked at in a row. The files after
/// them are waiting for them anyway.
const LOOKAHEAD: usize = 8;

/// How long a file that others build on may be missing or damaged before that is
/// reported as a problem and the others are applied without it. Until then a
/// slow download is the likely reason.
const LONG_WAIT_MICROS: i64 = 60 * 60 * 1_000_000;

/// What the target says about the log this device has written so far.
#[derive(Debug, PartialEq, Eq)]
enum OwnLog {
    Intact,
    /// Another copy of this database wrote to it.
    Shared,
    /// Files that were written earlier are not there, or not completely.
    Incomplete,
}

/// What kept files from being applied in one pass over the target.
#[derive(Default)]
struct Obstacles {
    /// Files that others wait for or that are announced but not readable yet.
    missing: BTreeSet<FileRef>,
    /// Files that are there but cannot be used, and why.
    damaged: BTreeMap<FileRef, String>,
    /// Those of both that keep other files from being applied.
    blocking: BTreeSet<String>,
    /// Files that are fine but wait for others.
    waiting: BTreeSet<String>,
}

/// How far reading the target got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PullProgress {
    /// Everything that is known to exist has been read.
    Complete,
    Partial,
    /// Partial for so long that waiting any longer is pointless.
    Overdue,
}

/// Current sync setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSetup {
    pub folder: PathBuf,
    pub last_synced_at: Option<DateTime<Utc>>,
}

/// Outcome of one [`Store::run_sync`] call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Local changes written to the target.
    pub changes_sent: usize,
    /// Remote changes merged into the local database.
    pub changes_received: usize,
    /// Conversations that were added or modified by other devices.
    pub conversations_changed: Vec<ConversationId>,
    pub conversations_deleted: Vec<ConversationId>,
    pub presets_changed: bool,
    pub prompt_templates_changed: bool,
    pub preferences_changed: bool,
    /// Sentences describing edits that collided. Nothing was discarded.
    pub conflicts: Vec<String>,
    /// Problems that kept some changes from being read or sent. They are
    /// retried by the next run.
    pub issues: Vec<String>,
    /// Devices with files that others build on and that have not arrived. While
    /// this is not zero, this device is not up to date.
    pub waiting_devices: usize,
}

impl SyncReport {
    /// Whether the run changed anything that the app shows. That can happen
    /// without receiving a file, for example when copies of losing values are
    /// made after a long wait.
    #[must_use]
    pub fn changed_local_data(&self) -> bool {
        !self.conversations_changed.is_empty()
            || !self.conversations_deleted.is_empty()
            || self.presets_changed
            || self.prompt_templates_changed
            || self.preferences_changed
    }
}

/// The losing side of a concurrent edit, kept for recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConflict {
    pub kind: String,
    pub record_id: String,
    pub payload_json: String,
}

/// True for failures confined to one remote file. They hold up the files that
/// build on it but must not stop the others.
fn is_file_problem(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sync(SyncError::CorruptFile { .. } | SyncError::Unsupported(_))
            | StoreError::Corrupt { .. }
            | StoreError::Core(_)
            | StoreError::Io(_)
    )
}

fn open_segment(
    vault: &Vault,
    device_id: &str,
    seq: i64,
    file_id: &str,
    bytes: &[u8],
) -> StoreResult<Segment> {
    #[derive(serde::Deserialize)]
    struct Header {
        version: u32,
    }
    let name = segment_name(device_id, seq, file_id);
    let corrupt = |reason: &str| SyncError::CorruptFile {
        file: name.clone(),
        reason: reason.to_owned(),
    };
    let plaintext = vault.unseal(&name, bytes).map_err(corrupt)?;
    // The content is authentic, so failing to parse it means a newer writer.
    match serde_json::from_slice::<Header>(&plaintext) {
        Ok(header) if header.version == SEGMENT_VERSION => {}
        _ => return Err(SyncError::Unsupported(name).into()),
    }
    let segment: Segment =
        serde_json::from_slice(&plaintext).map_err(|_| SyncError::Unsupported(name.clone()))?;
    if (
        segment.device_id.as_str(),
        segment.seq,
        segment.file_id.as_str(),
    ) != (device_id, seq, file_id)
    {
        return Err(corrupt("file does not match its name").into());
    }
    Ok(segment)
}

impl Store {
    /// Current sync setup, or `None` while sync is off.
    pub fn sync_setup(&self) -> StoreResult<Option<SyncSetup>> {
        self.with_read_conn(|conn| {
            load_profile(conn)?
                .map(|p| {
                    Ok(SyncSetup {
                        folder: PathBuf::from(p.folder),
                        last_synced_at: p
                            .last_synced_at
                            .map(|at| from_micros("last sync", at))
                            .transpose()?,
                    })
                })
                .transpose()
        })
    }

    /// Turns sync on for `folder`, or repeats the passphrase if sync is already
    /// on and the key was lost from the keychain.
    ///
    /// The first device creates the vault in the folder; later ones join it
    /// with the same passphrase. Only the derived key is stored, and only in
    /// the [`shale_core::SecretStore`].
    pub fn enable_sync(&self, folder: &Path, passphrase: &SecretKey) -> StoreResult<()> {
        if passphrase.expose().chars().count() < MIN_PASSPHRASE_CHARS {
            return Err(SyncError::WeakPassphrase(MIN_PASSPHRASE_CHARS).into());
        }
        let target = FolderTarget::open(folder)?;
        let (manifest, key, joining) = match target.read_manifest()? {
            Some(bytes) => {
                let manifest = VaultManifest::parse(&bytes, MANIFEST_NAME)?;
                let key = manifest.derive(passphrase)?;
                (manifest, key, true)
            }
            // Creating a second vault next to a half-downloaded one would lock
            // the devices out of each other's files.
            None if target.is_in_use()? => {
                return Err(SyncError::TargetUnavailable(format!(
                    "{ROOT_DIR} exists but its {MANIFEST_NAME} has not arrived yet; wait for the \
                     folder to finish downloading, or delete {ROOT_DIR} to start over"
                ))
                .into());
            }
            None => {
                let (manifest, key) = VaultManifest::create(passphrase)?;
                target.write_manifest(&serde_json::to_vec_pretty(&manifest)?)?;
                (manifest, key, false)
            }
        };
        self.use_vault(folder, manifest, &key, joining)
    }

    fn use_vault(
        &self,
        folder: &Path,
        manifest: VaultManifest,
        key: &SecretKey,
        joining: bool,
    ) -> StoreResult<()> {
        self.secrets().set(SYNC_KEY_ACCOUNT, key)?;
        let folder = folder
            .to_str()
            .ok_or_else(|| SyncError::TargetUnavailable("the path is not valid Unicode".into()))?
            .to_owned();
        self.with_tx(|tx| {
            if let Some(mut existing) = load_profile(tx)?
                && existing.vault_id == manifest.vault_id
            {
                existing.folder = folder;
                return save_profile(tx, &existing);
            }
            clear_state(tx)?;
            save_profile(
                tx,
                &SyncProfile {
                    folder,
                    vault_id: manifest.vault_id,
                    device_id: uuid::Uuid::new_v4().to_string(),
                    next_seq: 1,
                    last_hlc: if joining { joining_time() } else { 0 },
                    joining,
                    rereading: joining,
                    restored_from: None,
                    last_synced_at: None,
                    database_file: self.file_identity(),
                },
            )
        })
    }

    /// Turns sync off and removes the key. Local data and the files in the
    /// folder stay as they are.
    pub fn disable_sync(&self) -> StoreResult<()> {
        self.with_tx(|tx| clear_state(tx))?;
        self.secrets().delete(SYNC_KEY_ACCOUNT)?;
        Ok(())
    }

    /// Lists the losing side of every concurrent edit seen so far.
    pub fn list_sync_conflicts(&self) -> StoreResult<Vec<SyncConflict>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, record_id, payload_json FROM sync_conflicts
                 ORDER BY recorded_at, kind, record_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(SyncConflict {
                    kind: r.get(0)?,
                    record_id: r.get(1)?,
                    payload_json: r.get(2)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Exchanges changes with the sync folder once.
    ///
    /// Every step commits on its own and is safe to interrupt at any point.
    /// `cancelled` is polled between steps.
    pub fn run_sync(&self, cancelled: &dyn Fn() -> bool) -> StoreResult<SyncReport> {
        let profile = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?;
        self.leave_log_of_copied_file()?;
        let key = self
            .secrets()
            .get(SYNC_KEY_ACCOUNT)?
            .ok_or(SyncError::MissingKey)?;
        let target = FolderTarget::open(Path::new(&profile.folder))?;
        let manifest = target.read_manifest()?.ok_or_else(|| {
            SyncError::TargetUnavailable(format!("{MANIFEST_NAME} is missing from the folder"))
        })?;
        let manifest = VaultManifest::parse(&manifest, MANIFEST_NAME)?;
        if manifest.vault_id != profile.vault_id {
            return Err(SyncError::VaultMismatch.into());
        }
        let vault = manifest.unlock(&key)?;

        let mut report = SyncReport::default();
        let mut changes = Changes::default();
        let listing = target.list_segments()?;
        // Must happen before anything is captured under the current identity.
        let may_send = match self.check_own_log(&target, &vault, &listing) {
            Ok(OwnLog::Intact) => true,
            Ok(OwnLog::Shared) => {
                self.leave_shared_log(None)?;
                true
            }
            Ok(OwnLog::Incomplete) => {
                report.issues.push(SyncError::OwnFilesMissing.to_string());
                false
            }
            Err(err) if is_file_problem(&err) => {
                report.issues.push(err.to_string());
                false
            }
            Err(err) => return Err(err),
        };

        capture_changes(self, &vault, cancelled)?;
        // From here on remote changes may already be committed, so failures are
        // reported next to them. Returning an error would leave the caller
        // unaware that its view of the database is out of date.
        let mut failure = None;
        let mut has_copies = false;
        if !cancelled() {
            let settled = self
                .pull_segments(
                    &target,
                    &vault,
                    &listing,
                    cancelled,
                    &mut changes,
                    &mut report,
                )
                .and_then(|progress| self.settle(progress, &mut changes));
            match settled {
                Ok(settled) => has_copies = settled,
                Err(err) => failure = Some(err),
            }
        }
        // Send what was captured even if reading from others failed.
        if may_send
            && !cancelled()
            && let Err(err) = self.send_changes(
                &target,
                &vault,
                changes.received > 0 || has_copies,
                cancelled,
                &mut report,
            )
        {
            failure = failure.or(Some(err));
        }
        match failure {
            Some(err) => report.issues.push(err.to_string()),
            // "Last synced" must mean that nothing is known to be outstanding.
            None if cancelled() || !report.issues.is_empty() || report.waiting_devices > 0 => {}
            None => self.with_bookkeeping_tx(|tx| {
                if let Some(mut profile) = load_profile(tx)? {
                    profile.last_synced_at = Some(Utc::now().timestamp_micros());
                    save_profile(tx, &profile)?;
                }
                Ok(())
            })?,
        }

        let to_ids = |ids: BTreeSet<String>| {
            ids.iter()
                .map(|id| parse_id::<ConversationId>("conversation id", id))
                .collect::<StoreResult<Vec<_>>>()
        };
        report.changes_received = changes.received;
        report.conversations_changed = to_ids(changes.conversations)?;
        report.conversations_deleted = to_ids(changes.deleted_conversations)?;
        report.presets_changed = changes.presets;
        report.prompt_templates_changed = changes.prompt_templates;
        report.preferences_changed = changes.preferences;
        report.conflicts = changes.conflicts;
        Ok(report)
    }

    /// Called when the database is opened and before every run. If the file is a
    /// restored or copied one, it starts a new log before anything is written to
    /// it. What it holds at that moment is what the backup held.
    pub(crate) fn leave_log_of_copied_file(&self) -> StoreResult<()> {
        // Not with the read pool, which opens its connections only when they are needed.
        let Some(profile) = self.with_conn(|conn| load_profile(conn))? else {
            return Ok(());
        };
        let (Some(owner), Some(current)) = (&profile.database_file, self.file_identity()) else {
            return Ok(());
        };
        if *owner == current {
            return Ok(());
        }
        let backup = self.with_read_snapshot(|conn| {
            let mut backup = Vec::new();
            for key in changed_keys(conn)? {
                if let Some(local) = records::read_local(conn, &key)? {
                    backup.push((key, local.hash));
                }
            }
            Ok(backup)
        })?;
        self.leave_shared_log(Some(backup))
    }

    fn leave_shared_log(
        &self,
        backup: Option<Vec<(records::RecordKey, String)>>,
    ) -> StoreResult<()> {
        tracing::warn!("this database is a restored or copied one; syncing under a new device id");
        let database_file = self.file_identity();
        self.with_tx(|tx| {
            let mut profile = load_profile(tx)?.ok_or(SyncError::NotConfigured)?;
            if backup.is_some() {
                refetch_lost_rows(tx)?;
            }
            begin_new_log(tx, &mut profile, database_file, backup)
        })
    }

    /// Finds out whether this device may continue its own log.
    fn check_own_log(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
    ) -> StoreResult<OwnLog> {
        let own_id = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?
            .device_id;
        let applied = self.with_read_conn(applied_files)?;
        if listing
            .get(&own_id)
            .is_some_and(|files| files.iter().any(|(_, id)| !applied.contains(id)))
        {
            return Ok(OwnLog::Shared);
        }
        // Files of others can name files of this log that have not arrived yet.
        for (device, files) in listing.iter().filter(|(id, _)| **id != own_id) {
            let unread = files.iter().filter(|(_, id)| !applied.contains(id));
            for (seq, file_id) in unread.take(LOOKAHEAD) {
                // Problems with a file are reported when it is applied.
                let segment = target
                    .read_segment(device, *seq, file_id)
                    .ok()
                    .flatten()
                    .and_then(|bytes| open_segment(vault, device, *seq, file_id, &bytes).ok());
                let names_unknown_file = segment.is_some_and(|segment| {
                    segment.causes.tips().any(|tip| {
                        tip.device == own_id
                            && tip
                                .lineage
                                .first()
                                .is_some_and(|(_, id)| !applied.contains(id))
                    })
                });
                if names_unknown_file {
                    return Ok(OwnLog::Shared);
                }
            }
        }
        let Some((seq, file_id)) = self.with_read_conn(|conn| newest_sent_file(conn, &own_id))?
        else {
            return Ok(OwnLog::Intact);
        };
        let header = target.read_segment_header(&own_id, seq, &file_id)?;
        Ok(
            if header.and_then(|header| blob_id(&header)) == Some(file_id) {
                OwnLog::Intact
            } else {
                OwnLog::Incomplete
            },
        )
    }

    /// Captures what the merge changed, if anything, and uploads the outbox.
    fn send_changes(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        merged: bool,
        cancelled: &dyn Fn() -> bool,
        report: &mut SyncReport,
    ) -> StoreResult<()> {
        if merged {
            capture_changes(self, vault, cancelled)?;
        }
        self.push_segments(target, cancelled, report)
    }

    /// Settles the losing values of this device, unless files that can still show
    /// that they were no conflicts are outstanding. Returns whether anything changed.
    fn settle(&self, progress: PullProgress, changes: &mut Changes) -> StoreResult<bool> {
        self.with_tx(|tx| {
            let mut profile = load_profile(tx)?.ok_or(SyncError::NotConfigured)?;
            if profile.rereading {
                if progress == PullProgress::Partial {
                    return Ok(false);
                }
                profile.rereading = false;
                save_profile(tx, &profile)?;
            }
            Ok(settle_losers(tx, changes)? > 0)
        })
    }

    /// Applies everything that can be applied and records what is missing.
    fn pull_segments(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
        report: &mut SyncReport,
    ) -> StoreResult<PullProgress> {
        let now = Utc::now().timestamp_micros();
        let is_overdue = |file: &MissingFile| file.given_up || now - file.since > LONG_WAIT_MICROS;
        let mut obstacles = loop {
            let known_missing = self.with_read_conn(missing_files)?;
            let overdue: BTreeSet<&String> = known_missing
                .iter()
                .filter(|(_, file)| is_overdue(file))
                .map(|(id, _)| id)
                .collect();
            let (progress, obstacles) =
                self.pull_once(target, vault, listing, &overdue, cancelled, changes)?;
            if cancelled() {
                return Ok(PullProgress::Partial);
            }
            if progress {
                continue;
            }
            let hopeless: Vec<&String> = obstacles
                .blocking
                .iter()
                .filter(|id| overdue.contains(id) && !obstacles.waiting.contains(*id))
                .collect();
            if hopeless.is_empty() {
                break obstacles;
            }
            // From here on others no longer wait for these files.
            self.with_tx(|tx| hopeless.iter().try_for_each(|id| give_up(tx, id)))?;
        };
        self.complete_content(target, vault, changes, &mut obstacles.missing)?;

        // Files that were read before should still be there. Without them, no
        // other device can join.
        let own_id = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?
            .device_id;
        let pending: BTreeSet<String> = self
            .with_read_conn(pending_files)?
            .into_iter()
            .map(|file| file.file_id)
            .collect();
        for file in self.with_read_conn(newest_files)? {
            // The listing can also be older than what was just read.
            let is_listed = listing
                .get(&file.device)
                .is_some_and(|files| files.contains(&(file.seq, file.file_id.clone())));
            if file.device != own_id
                && !pending.contains(&file.file_id)
                && !is_listed
                && target
                    .read_segment_header(&file.device, file.seq, &file.file_id)?
                    .is_none()
            {
                obstacles.missing.insert(file);
            }
        }

        let observed: BTreeSet<&String> = obstacles
            .missing
            .iter()
            .chain(obstacles.damaged.keys())
            .map(|file| &file.file_id)
            .collect();
        let mut missing = self.with_read_conn(missing_files)?;
        if !observed.is_empty() || !missing.is_empty() {
            missing = self.with_bookkeeping_tx(|tx| {
                note_missing(
                    tx,
                    obstacles.missing.iter().chain(obstacles.damaged.keys()),
                    now,
                )?;
                for id in missing.keys().filter(|id| !observed.contains(id)) {
                    forget_missing(tx, id)?;
                }
                missing_files(tx)
            })?;
        }
        let is_done = missing.is_empty() && obstacles.damaged.is_empty();
        let all_overdue = missing.values().all(&is_overdue);
        // Damaged files have a message of their own.
        for file in obstacles.damaged.keys() {
            missing.remove(&file.file_id);
        }
        report.issues.extend(obstacles.damaged.into_values());
        let waiting: BTreeSet<&String> = missing.values().map(|file| &file.device).collect();
        report.waiting_devices = waiting.len();
        if missing.values().any(is_overdue) {
            report
                .issues
                .push(SyncError::FilesOverdue(waiting.len()).to_string());
        }
        Ok(if is_done {
            PullProgress::Complete
        } else if all_overdue {
            PullProgress::Overdue
        } else {
            PullProgress::Partial
        })
    }

    /// Offers every file that was not applied yet once. Returns whether any was
    /// applied, in which case another pass can get further.
    fn pull_once(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
        overdue: &BTreeSet<&String>,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
    ) -> StoreResult<(bool, Obstacles)> {
        let applied = self.with_read_conn(applied_files)?;
        let mut obstacles = Obstacles::default();
        let mut progress = false;
        for (device, files) in listing {
            let is_known = files.iter().any(|(_, id)| applied.contains(id));
            let mut failures = 0;
            for (seq, file_id) in files.iter().filter(|(_, id)| !applied.contains(id)) {
                if cancelled() {
                    return Ok((progress, obstacles));
                }
                if failures == LOOKAHEAD {
                    break;
                }
                let file = FileRef {
                    device: device.clone(),
                    seq: *seq,
                    file_id: file_id.clone(),
                };
                let outcome = match target.read_segment(device, *seq, file_id) {
                    Ok(None) => {
                        obstacles.missing.insert(file);
                        failures += usize::from(!overdue.contains(file_id));
                        continue;
                    }
                    // Two devices that were set up before the folder had synced
                    // each created a vault, and only one of them remained.
                    Ok(Some(bytes)) if !is_known && vault.is_foreign(&bytes) => break,
                    Ok(Some(bytes)) => {
                        open_segment(vault, device, *seq, file_id, &bytes).and_then(|segment| {
                            self.offer_segment(vault, &segment, cancelled, changes)
                        })
                    }
                    Err(err) => Err(err),
                };
                match outcome {
                    Ok(ApplyOutcome::Applied) => progress = true,
                    Ok(ApplyOutcome::Waiting(causes)) => {
                        failures += 1;
                        obstacles.waiting.insert(file.file_id);
                        for cause in causes {
                            obstacles.blocking.insert(cause.file_id.clone());
                            obstacles.missing.insert(cause);
                        }
                    }
                    // The next run continues here.
                    Ok(ApplyOutcome::LocalEditsPending) => {
                        obstacles.missing.insert(file);
                        break;
                    }
                    Err(err) if is_file_problem(&err) => {
                        obstacles.damaged.insert(file, err.to_string());
                        failures += usize::from(!overdue.contains(file_id));
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        let damaged = &obstacles.damaged;
        obstacles.missing.retain(|file| !damaged.contains_key(file));
        Ok((progress, obstacles))
    }

    fn offer_segment(
        &self,
        vault: &Vault,
        segment: &Segment,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
    ) -> StoreResult<ApplyOutcome> {
        let mut retries = 0;
        loop {
            let mut segment_changes = Changes::default();
            let outcome = self.with_tx(|tx| apply_segment(tx, segment, &mut segment_changes))?;
            match outcome {
                ApplyOutcome::Applied => changes.merge(segment_changes),
                ApplyOutcome::LocalEditsPending if retries < MAX_CAPTURE_RETRIES => {
                    retries += 1;
                    capture_changes(self, vault, cancelled)?;
                    continue;
                }
                _ => {}
            }
            return Ok(outcome);
        }
    }

    /// Reads content from the log that is not stored here, for example because a
    /// chat was deleted before a new message in it arrived, or because a rescued
    /// database lost it.
    fn complete_content(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        changes: &mut Changes,
        missing: &mut BTreeSet<FileRef>,
    ) -> StoreResult<()> {
        // Folders come first. A chat whose folder is missing is stored without
        // one, and the next capture would send that as a change.
        let wanted = self.with_read_conn(wanted_records)?;
        if !wanted.is_empty() {
            let mut found = HashMap::new();
            self.read_wanted(target, vault, wanted, &mut found, missing)?;
            let mut fetched = Changes::default();
            self.with_tx(|tx| complete_records(tx, found, &mut fetched))?;
            changes.merge(fetched);
        }

        for conversation in self.with_read_conn(incomplete_conversations)? {
            let mut found = HashMap::new();
            loop {
                let wanted =
                    self.with_read_conn(|conn| wanted_content(conn, &conversation, &found))?;
                let before = found.len();
                self.read_wanted(target, vault, wanted, &mut found, missing)?;
                if found.len() == before {
                    break;
                }
            }
            let mut fetched = Changes::default();
            self.with_tx(|tx| complete_conversation(tx, &conversation, found, &mut fetched))?;
            changes.merge(fetched);
        }
        Ok(())
    }

    /// Looks up content in the files that hold it.
    fn read_wanted(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        wanted: Vec<Wanted>,
        found: &mut HashMap<records::RecordKey, (state::Version, serde_json::Value)>,
        missing: &mut BTreeSet<FileRef>,
    ) -> StoreResult<()> {
        let mut by_file: BTreeMap<String, Vec<Wanted>> = BTreeMap::new();
        for wanted in wanted {
            let file = wanted.version.file_id.clone();
            by_file.entry(file).or_default().push(wanted);
        }
        for (file_id, wanted) in by_file {
            let Some(segment) = self.read_again(target, vault, &file_id, missing)? else {
                continue;
            };
            let mut ops: HashMap<i64, serde_json::Value> = segment
                .ops
                .into_iter()
                .map(|op| (op.hlc, op.payload))
                .collect();
            for wanted in wanted {
                if let Some(payload) = ops.remove(&wanted.version.hlc) {
                    found.insert(wanted.key, (wanted.version, payload));
                }
            }
        }
        Ok(())
    }

    /// Reads a file that was written or applied before.
    fn read_again(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        file_id: &str,
        missing: &mut BTreeSet<FileRef>,
    ) -> StoreResult<Option<Segment>> {
        let (file, sealed) = self.with_read_conn(|conn| {
            let file = conn.query_row(
                "SELECT device_id, seq FROM sync_files WHERE file_id = ?1",
                params![file_id],
                |r| {
                    Ok(FileRef {
                        device: r.get(0)?,
                        seq: r.get(1)?,
                        file_id: file_id.to_owned(),
                    })
                },
            )?;
            Ok((file, sealed_file(conn, file_id)?))
        })?;
        let segment = match sealed {
            Some(bytes) => Ok(Some(bytes)),
            None => target.read_segment(&file.device, file.seq, file_id),
        }
        .and_then(|bytes| {
            bytes
                .map(|bytes| open_segment(vault, &file.device, file.seq, file_id, &bytes))
                .transpose()
        });
        match segment {
            Ok(Some(segment)) => Ok(Some(segment)),
            Err(err) if !is_file_problem(&err) => Err(err),
            _ => {
                missing.insert(file);
                Ok(None)
            }
        }
    }

    /// Uploads the outbox in order.
    fn push_segments(
        &self,
        target: &dyn SyncTarget,
        cancelled: &dyn Fn() -> bool,
        report: &mut SyncReport,
    ) -> StoreResult<()> {
        for file in self.with_read_conn(pending_files)? {
            if cancelled() {
                break;
            }
            let OutboxFile {
                device_id,
                seq,
                file_id,
                changes,
            } = file;
            let Some(sealed) = self.with_read_conn(|conn| sealed_file(conn, &file_id))? else {
                continue;
            };
            // It can be there already after a crash, or half of it.
            let is_there = target
                .read_segment(&device_id, seq, &file_id)
                .is_ok_and(|bytes| bytes.as_ref() == Some(&sealed));
            if !is_there {
                target.write_segment(&device_id, seq, &file_id, &sealed)?;
            }
            self.with_tx(|tx| mark_sent(tx, &file_id))?;
            report.changes_sent += changes as usize;
        }
        Ok(())
    }
}
