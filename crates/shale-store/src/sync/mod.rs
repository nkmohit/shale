//! Opt-in, end-to-end encrypted sync between a user's own devices.
//!
//! Every device appends small encrypted segments to its own directory on a
//! target the user owns and reads the segments of the others. There is no
//! server and no shared mutable file. See `docs/SYNC.md` for the design.
//!
//! Sync is off until [`Store::enable_sync`] is called. Everything here blocks
//! on disk and SQLite, so callers must use a background worker.

mod apply;
mod capture;
mod error;
mod records;
mod state;
mod target;
mod vault;

#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::params;
use shale_core::{ConversationId, SecretKey};

pub use error::SyncError;
pub use vault::MIN_PASSPHRASE_CHARS;

use self::apply::{ApplyOutcome, Changes, apply_segment, settle_losers};
use self::capture::capture_changes;
use self::state::{
    KnownSegment, Segment, SyncProfile, clear_state, followed_devices, fork_identity, last_segment,
    load_profile, mark_sent, pending_segments, rewind_device, save_profile, segment_before,
    update_waiting,
};
use self::target::{FolderTarget, ROOT_DIR, SegmentListing, SyncTarget, segment_name};
use self::vault::{Vault, VaultManifest, blob_id};
use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{from_micros, parse_id};

/// `app_settings` key holding the serialized [`shale_core::AppPreferences`].
pub const PREFERENCES_SETTING_KEY: &str = "ui.preferences.v1";

/// Keychain account of the derived sync key.
pub const SYNC_KEY_ACCOUNT: &str = "sync:key";

/// Format version of a segment. Bump it for anything an older build would
/// misread; older builds then stop at that segment and ask for an update.
const SEGMENT_VERSION: u32 = 1;

const MANIFEST_NAME: &str = "vault.json";

/// How often one segment may be retried because the user edited a record in it
/// between capture and apply. The next run continues where this one stopped.
const MAX_CAPTURE_RETRIES: usize = 3;

/// How many of the newest files of each log are compared with the target in
/// every run. Comparing all of them would make a cloud client download files it
/// has moved off the disk.
const CHECKED_FILES: usize = 16;

/// How long a device may wait for missing files before that is reported as a
/// problem. Until then a slow download is the likely reason.
const LONG_WAIT_MICROS: i64 = 60 * 60 * 1_000_000;

/// What the target says about the log this device has written so far.
#[derive(Debug, PartialEq, Eq)]
enum OwnLog {
    Intact,
    /// Another copy of this database wrote to it, or may do so.
    Shared,
    /// Files that were written earlier are not there, or not completely.
    Incomplete,
}

/// Content of the place on the target where a pending segment goes.
enum Slot {
    /// Nothing, or our own interrupted upload.
    Free,
    /// The segment is already there.
    Sent,
    /// A file that this database did not write.
    Taken,
}

/// Why reading a device's log stopped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PullEnd {
    /// There is no further file to read now.
    EndOfFiles,
    WaitingForPeers,
    /// The log belongs to another vault, so none of it concerns this one.
    OtherVault,
    /// See [`ApplyOutcome::OwnLogContinued`].
    OwnLogContinued,
    /// See [`ApplyOutcome::Discontinued`]. Another log may still explain it.
    Discontinued,
    /// See [`ApplyOutcome::Superseded`].
    Superseded,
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
    /// Devices with changes that cannot be read yet because files have not
    /// arrived. While this is not zero, this device is not up to date.
    pub waiting_devices: usize,
}

/// The losing side of a concurrent edit, kept for recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConflict {
    pub kind: String,
    pub record_id: String,
    pub payload_json: String,
}

/// True for failures confined to one remote file. They stop that device's log
/// but must not stop the others.
fn is_file_problem(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sync(SyncError::CorruptFile { .. } | SyncError::Unsupported(_))
            | StoreError::Corrupt { .. }
            | StoreError::Core(_)
            | StoreError::Io(_)
    )
}

fn open_segment(vault: &Vault, device_id: &str, seq: i64, bytes: &[u8]) -> StoreResult<Segment> {
    #[derive(serde::Deserialize)]
    struct Header {
        version: u32,
    }
    let name = segment_name(device_id, seq);
    let plaintext = vault
        .unseal(&name, bytes)
        .map_err(|reason| SyncError::CorruptFile {
            file: name.clone(),
            reason: reason.to_owned(),
        })?;
    // The content is authentic, so failing to parse it means a newer writer.
    match serde_json::from_slice::<Header>(&plaintext) {
        Ok(header) if header.version == SEGMENT_VERSION => {}
        _ => return Err(SyncError::Unsupported(name).into()),
    }
    let mut segment: Segment =
        serde_json::from_slice(&plaintext).map_err(|_| SyncError::Unsupported(name.clone()))?;
    if segment.device_id != device_id || segment.seq != seq {
        return Err(SyncError::CorruptFile {
            file: name,
            reason: "file does not match its name".to_owned(),
        }
        .into());
    }
    segment.file_id = blob_id(bytes).unwrap_or_default();
    Ok(segment)
}

/// Whether the target now holds a different, complete file in place of a
/// segment that was already sent or applied. A missing or partial file says
/// nothing about its content, so it does not count.
fn was_replaced(
    target: &dyn SyncTarget,
    vault: &Vault,
    device: &str,
    known: &KnownSegment,
) -> StoreResult<bool> {
    let Some(header) = target.read_segment_header(device, known.seq)? else {
        return Ok(false);
    };
    if blob_id(&header).as_ref() == Some(&known.file_id) {
        return Ok(false);
    }
    Ok(target
        .read_segment(device, known.seq)?
        .is_some_and(|bytes| open_segment(vault, device, known.seq, &bytes).is_ok()))
}

fn inspect_slot(
    target: &dyn SyncTarget,
    vault: &Vault,
    device: &str,
    seq: i64,
    sealed: &[u8],
) -> StoreResult<Slot> {
    Ok(match target.read_segment(device, seq)? {
        Some(existing) if existing == sealed => Slot::Sent,
        Some(existing) if open_segment(vault, device, seq, &existing).is_ok() => Slot::Taken,
        _ => Slot::Free,
    })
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
        self.secrets().set(SYNC_KEY_ACCOUNT, &key)?;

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
                    last_hlc: 0,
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
                self.fork_sync_identity(&target, &vault)?;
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

    /// Finds out whether this device may continue its own log.
    fn check_own_log(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
    ) -> StoreResult<OwnLog> {
        let profile = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?;
        // A restored backup cannot rely on the target to show that its log went
        // on: the newer files may not have been downloaded yet.
        if let (Some(owner), Some(current)) = (&profile.database_file, self.file_identity())
            && *owner != current
        {
            return Ok(OwnLog::Shared);
        }
        let own_id = &profile.device_id;
        if listing
            .get(own_id)
            .and_then(|segments| segments.last())
            .is_some_and(|last| *last >= profile.next_seq)
        {
            return Ok(OwnLog::Shared);
        }
        // An upload can finish right before a crash. Settle that first, because
        // other devices may already have read the file.
        for seq in self.with_read_conn(pending_segments)? {
            let (sealed, _) = self.outbox_entry(seq)?;
            match inspect_slot(target, vault, own_id, seq, &sealed)? {
                Slot::Sent => self.with_tx(|tx| mark_sent(tx, own_id, seq))?,
                Slot::Taken => return Ok(OwnLog::Shared),
                Slot::Free => break,
            }
        }
        // Has to be known before the next capture, which would otherwise date the
        // content of the backup as new.
        if !profile.rereading && self.has_unknown_readers(target, vault, listing, own_id)? {
            return Ok(OwnLog::Shared);
        }
        let last = self.with_read_conn(|conn| last_segment(conn, own_id))?;
        if self.last_undisputed_segment(target, vault, own_id)? != last {
            return Ok(OwnLog::Shared);
        }
        let Some(last) = last else {
            return Ok(OwnLog::Intact);
        };
        let header = target.read_segment_header(own_id, last.seq)?;
        let is_there = header.and_then(|header| blob_id(&header)) == Some(last.file_id);
        Ok(if is_there {
            OwnLog::Intact
        } else {
            OwnLog::Incomplete
        })
    }

    /// Whether another device has read files under this device's id that this
    /// database never wrote. Only files that were not applied yet can show it.
    fn has_unknown_readers(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
        own_id: &str,
    ) -> StoreResult<bool> {
        let sent = self
            .with_read_conn(|conn| last_segment(conn, own_id))?
            .map_or(0, |known| known.last_hlc);
        for (device, segments) in listing.iter().filter(|(id, _)| *id != own_id) {
            let known = self.with_read_conn(|conn| last_segment(conn, device))?;
            let mut next = known.map_or(1, |known| known.seq + 1);
            while segments.contains(&next) {
                // Problems with a file are reported when it is applied.
                let segment = target
                    .read_segment(device, next)
                    .ok()
                    .flatten()
                    .and_then(|bytes| open_segment(vault, device, next, &bytes).ok());
                let Some(segment) = segment else { break };
                if segment.seen.get(own_id).is_some_and(|seen| *seen > sent) {
                    return Ok(true);
                }
                next += 1;
            }
        }
        Ok(false)
    }

    /// Newest known segment of `device` before the first one that the target
    /// contradicts. Looks at [`CHECKED_FILES`] files, and further back as long
    /// as it finds replaced ones.
    fn last_undisputed_segment(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        device: &str,
    ) -> StoreResult<Option<KnownSegment>> {
        let mut undisputed = self.with_read_conn(|conn| last_segment(conn, device))?;
        let mut next = undisputed.clone();
        let mut checked = 0;
        while checked < CHECKED_FILES
            && let Some(segment) = next
        {
            next = self.with_read_conn(|conn| segment_before(conn, device, segment.seq))?;
            checked += 1;
            if was_replaced(target, vault, device, &segment)? {
                undisputed.clone_from(&next);
                checked = 0;
            }
        }
        Ok(undisputed)
    }

    /// Reads a pending segment and the number of changes in it.
    fn outbox_entry(&self, seq: i64) -> StoreResult<(Vec<u8>, u32)> {
        self.with_read_conn(|conn| {
            Ok(conn.query_row(
                "SELECT sealed, changes FROM sync_outbox WHERE seq = ?1",
                params![seq],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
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
        if !self.push_segments(target, vault, cancelled, report)? {
            self.fork_sync_identity(target, vault)?;
            capture_changes(self, vault, cancelled)?;
            self.push_segments(target, vault, cancelled, report)?;
        }
        Ok(())
    }

    fn fork_sync_identity(&self, target: &dyn SyncTarget, vault: &Vault) -> StoreResult<()> {
        tracing::warn!("this database is a restored or copied one; syncing under a new device id");
        let own_id = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?
            .device_id;
        let last_good = self.last_undisputed_segment(target, vault, &own_id)?;
        self.with_tx(|tx| {
            let mut profile = load_profile(tx)?.ok_or(SyncError::NotConfigured)?;
            fork_identity(tx, &mut profile, last_good.as_ref(), self.file_identity())
        })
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

    /// Applies everything that can be applied and records who is waiting.
    fn pull_segments(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
        report: &mut SyncReport,
    ) -> StoreResult<PullProgress> {
        let (own_id, ends, unread) = loop {
            let own_id = self
                .with_read_conn(load_profile)?
                .ok_or(SyncError::NotConfigured)?
                .device_id;
            let mut issues = Vec::new();
            let ends = self.pull_all(
                target,
                vault,
                listing,
                &own_id,
                cancelled,
                changes,
                &mut issues,
            )?;
            if cancelled() {
                return Ok(PullProgress::Partial);
            }
            if ends.values().any(|end| *end == PullEnd::OwnLogContinued) {
                // The new id is in nobody's files, so this happens only once.
                self.fork_sync_identity(target, vault)?;
                capture_changes(self, vault, cancelled)?;
                continue;
            }
            let unread = !issues.is_empty();
            report.issues.extend(issues);
            break (own_id, ends, unread);
        };

        let followed = self.with_read_conn(|conn| followed_devices(conn, &own_id))?;
        let mut waiting = BTreeSet::new();
        for device in listing.keys().chain(followed.keys()) {
            if *device == own_id {
                continue;
            }
            let is_waiting = match ends.get(device) {
                // The log could not be read; that is reported as an issue instead.
                None if listing.contains_key(device) => false,
                Some(PullEnd::OtherVault | PullEnd::Superseded | PullEnd::Discontinued) => false,
                Some(PullEnd::WaitingForPeers) => true,
                _ => {
                    let listed = listing.get(device).and_then(|segments| segments.last());
                    let listed = listed.copied().unwrap_or(0);
                    let known = followed.get(device).copied().unwrap_or(0);
                    // Either a later file is announced but not readable yet, or
                    // files that were read before are gone. The listing can also
                    // be older than what was just read, which is fine.
                    listed > known
                        || (listed < known && target.read_segment_header(device, known)?.is_none())
                }
            };
            if is_waiting {
                waiting.insert(device.clone());
            }
        }
        report.waiting_devices = waiting.len();
        let now = Utc::now().timestamp_micros();
        let since = self.with_bookkeeping_tx(|tx| update_waiting(tx, &waiting, now))?;
        if since.is_some_and(|since| now - since > LONG_WAIT_MICROS) {
            report
                .issues
                .push(SyncError::FilesOverdue(waiting.len()).to_string());
            return Ok(PullProgress::Overdue);
        }
        Ok(if unread || !waiting.is_empty() {
            PullProgress::Partial
        } else {
            PullProgress::Complete
        })
    }

    /// Applies remote segments until nothing more can be applied. Devices can
    /// wait for each other, so the loop repeats as long as one makes progress.
    ///
    /// Returns how it ended for every device whose log could be read. Problems
    /// of single files go to `issues`.
    #[allow(clippy::too_many_arguments)]
    fn pull_all(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        listing: &SegmentListing,
        own_id: &str,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
        issues: &mut Vec<String>,
    ) -> StoreResult<BTreeMap<String, PullEnd>> {
        let mut ends = BTreeMap::new();
        let mut devices: Vec<&String> = listing.keys().filter(|id| *id != own_id).collect();
        while !devices.is_empty() {
            let mut progress = false;
            let mut waiting = Vec::new();
            for device in devices {
                let first_listed = listing[device].first().copied();
                match self.pull_device(target, vault, device, first_listed, cancelled, changes) {
                    Ok((applied, end)) => {
                        progress |= applied;
                        ends.insert(device.clone(), end);
                        match end {
                            PullEnd::WaitingForPeers | PullEnd::Discontinued => {
                                waiting.push(device);
                            }
                            PullEnd::OwnLogContinued => return Ok(ends),
                            PullEnd::EndOfFiles | PullEnd::OtherVault | PullEnd::Superseded => {}
                        }
                    }
                    Err(err) if is_file_problem(&err) => {
                        ends.remove(device);
                        issues.push(err.to_string());
                    }
                    Err(err) => return Err(err),
                }
                if cancelled() {
                    return Ok(ends);
                }
            }
            devices = waiting;
            if !progress {
                break;
            }
        }
        for (device, _) in ends
            .iter()
            .filter(|(_, end)| **end == PullEnd::Discontinued)
        {
            let known = self.with_read_conn(|conn| last_segment(conn, device))?;
            let err = SyncError::CorruptFile {
                file: segment_name(device, known.map_or(1, |known| known.seq + 1)),
                reason: "it does not continue the file before it, which was replaced".to_owned(),
            };
            issues.push(err.to_string());
        }
        Ok(ends)
    }

    /// Applies consecutive segments of one device. Returns whether any was
    /// applied and why it stopped.
    fn pull_device(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        device: &str,
        first_listed: Option<i64>,
        cancelled: &dyn Fn() -> bool,
        changes: &mut Changes,
    ) -> StoreResult<(bool, PullEnd)> {
        let last = self.with_read_conn(|conn| last_segment(conn, device))?;
        match &last {
            // Two devices that were set up before the folder had synced each
            // created a vault, and only one of them remained.
            None => {
                if let Some(first) = first_listed
                    && let Some(header) = target.read_segment_header(device, first)?
                    && vault.is_foreign(&header)
                {
                    return Ok((false, PullEnd::OtherVault));
                }
            }
            // Two copies of one database wrote the same number and the provider
            // kept the other file. Read on from where both agree.
            Some(last) => {
                let good = self.last_undisputed_segment(target, vault, device)?;
                if good.as_ref() != Some(last) {
                    let seq = good.map_or(0, |segment| segment.seq);
                    self.with_tx(|tx| rewind_device(tx, device, seq))?;
                }
            }
        }

        let mut progress = false;
        let mut retries = 0;
        while !cancelled() {
            let next = self
                .with_read_conn(|conn| last_segment(conn, device))?
                .map_or(1, |known| known.seq + 1);
            let Some(bytes) = target.read_segment(device, next)? else {
                return Ok((progress, PullEnd::EndOfFiles));
            };
            let segment = open_segment(vault, device, next, &bytes)?;
            loop {
                let mut segment_changes = Changes::default();
                match self.with_tx(|tx| apply_segment(tx, &segment, &mut segment_changes))? {
                    ApplyOutcome::Applied => {
                        changes.merge(segment_changes);
                        progress = true;
                        break;
                    }
                    ApplyOutcome::WaitingForPeers => {
                        return Ok((progress, PullEnd::WaitingForPeers));
                    }
                    ApplyOutcome::OwnLogContinued => {
                        return Ok((progress, PullEnd::OwnLogContinued));
                    }
                    ApplyOutcome::Discontinued => {
                        return Ok((progress, PullEnd::Discontinued));
                    }
                    ApplyOutcome::Superseded { newly } => {
                        return Ok((progress || newly, PullEnd::Superseded));
                    }
                    ApplyOutcome::LocalEditsPending if retries < MAX_CAPTURE_RETRIES => {
                        retries += 1;
                        capture_changes(self, vault, cancelled)?;
                    }
                    ApplyOutcome::LocalEditsPending => {
                        return Ok((progress, PullEnd::EndOfFiles));
                    }
                }
            }
        }
        Ok((progress, PullEnd::EndOfFiles))
    }

    /// Uploads the outbox in order. Returns `false` if another copy of this
    /// database already used one of our segment numbers for something else.
    fn push_segments(
        &self,
        target: &dyn SyncTarget,
        vault: &Vault,
        cancelled: &dyn Fn() -> bool,
        report: &mut SyncReport,
    ) -> StoreResult<bool> {
        let profile = self
            .with_read_conn(load_profile)?
            .ok_or(SyncError::NotConfigured)?;
        for seq in self.with_read_conn(pending_segments)? {
            if cancelled() {
                break;
            }
            let (sealed, count) = self.outbox_entry(seq)?;
            match inspect_slot(target, vault, &profile.device_id, seq, &sealed)? {
                Slot::Sent => {}
                Slot::Taken => return Ok(false),
                Slot::Free => target.write_segment(&profile.device_id, seq, &sealed)?,
            }
            self.with_tx(|tx| mark_sent(tx, &profile.device_id, seq))?;
            report.changes_sent += count as usize;
        }
        Ok(true)
    }
}
