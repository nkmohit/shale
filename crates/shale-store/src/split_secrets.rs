//! Splits secrets that are too long for one OS credential across several.
//!
//! Windows Credential Manager holds at most 2,560 bytes (1,280 UTF-16 units) per
//! credential, which bearer tokens and signed URL queries can exceed.
//!
//! A secret that fits is stored as is under its account. A longer one is stored as
//! parts under derived accounts, and the account itself holds a manifest:
//!
//! ```text
//! <account>                    shale-split-v1:<slot>:<tag>:<part count>
//! <account>#shale-split-a-0    <tag>:<first part>
//! <account>#shale-split-a-1    <tag>:<second part>
//! ```
//!
//! The account entry is the only commit point. An update writes its parts to the
//! slot (`a` or `b`) that the current manifest does not use, then replaces the
//! account entry in one write, then removes the old parts. An interruption at any
//! step therefore leaves either the old or the new secret readable. Every write also
//! has a random tag, repeated in each part, so parts of two writes never combine.
//!
//! The slot names are fixed so that parts left by an interrupted operation can be
//! found and removed by the next `set` or `delete` of the account. That search stops at
//! the first missing part. If a part was removed from outside, only the manifest tells
//! how many there are, so the others are removed before the manifest is.

use std::sync::{PoisonError, RwLock};

use shale_core::{CoreError, CoreResult, SecretKey, SecretStore};
use uuid::Uuid;

const MANIFEST_PREFIX: &str = "shale-split-v1:";

/// Length of a hyphen-free UUID plus the `:` that separates it from the part.
const TAG_OVERHEAD_UNITS: usize = 33;

/// Reads repeated because another process replaced the secret in between.
const MAX_READ_ATTEMPTS: usize = 3;

/// Most parts removed on the word of a manifest, so that a damaged count cannot keep
/// an operation busy forever. Enough for a secret of more than a million characters.
const MAX_PARTS_TO_REMOVE: usize = 1024;

/// Serializes the multi-entry operations of this process. It is global because
/// every store handle for a service addresses the same OS credentials.
static ENTRY_LOCK: RwLock<()> = RwLock::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    A,
    B,
}

impl Slot {
    const ALL: [Self; 2] = [Self::A, Self::B];

    fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    fn part_account(self, account: &str, index: usize) -> String {
        format!("{account}#shale-split-{}-{index}", self.name())
    }
}

/// Describes where the parts of a split secret are. Contains no secret data.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    slot: Slot,
    tag: String,
    parts: usize,
}

impl Manifest {
    fn encode(&self) -> SecretKey {
        SecretKey::new(format!(
            "{MANIFEST_PREFIX}{}:{}:{}",
            self.slot.name(),
            self.tag,
            self.parts
        ))
    }

    fn parse(value: &str) -> Option<Self> {
        let mut fields = value.strip_prefix(MANIFEST_PREFIX)?.split(':');
        let slot_name = fields.next()?;
        let slot = Slot::ALL.into_iter().find(|s| s.name() == slot_name)?;
        let tag = fields.next()?.to_owned();
        let parts = fields.next()?.parse().ok()?;
        fields.next().is_none().then_some(Self { slot, tag, parts })
    }
}

/// Single OS credentials, as [`SplitSecretStore`] needs them.
pub(crate) trait CredentialEntries: SecretStore {
    /// Like `get`, but a value that is not text is `None` instead of an error. Shale
    /// did not write it, so it is no manifest, and it must stay possible to replace
    /// or delete it.
    fn get_text(&self, account: &str) -> CoreResult<Option<SecretKey>>;
}

/// [`SecretStore`] over `entries`, each of which holds at most `max_units`
/// UTF-16 code units.
pub(crate) struct SplitSecretStore<'a> {
    entries: &'a dyn CredentialEntries,
    max_units: usize,
}

impl<'a> SplitSecretStore<'a> {
    pub(crate) fn new(entries: &'a dyn CredentialEntries, max_units: usize) -> Self {
        Self { entries, max_units }
    }

    /// Reads the parts named by `manifest`, or `None` if they are not all present
    /// and from the same write.
    fn read_parts(&self, account: &str, manifest: &Manifest) -> CoreResult<Option<SecretKey>> {
        let mut parts = Vec::new();
        for index in 0..manifest.parts {
            let part_account = manifest.slot.part_account(account, index);
            let Some(part) = self.entries.get(&part_account)? else {
                return Ok(None);
            };
            if untagged(&part, &manifest.tag).is_none() {
                return Ok(None);
            }
            parts.push(part);
        }
        // Exact capacity: growing the buffer would leave copies of the secret behind.
        let mut joined = String::with_capacity(parts.iter().map(SecretKey::len).sum());
        for part in &parts {
            joined.push_str(untagged(part, &manifest.tag).unwrap_or_default());
        }
        Ok(Some(SecretKey::new(joined)))
    }

    /// Returns the manifest in the account entry, if the secret is split.
    fn current_manifest(&self, account: &str) -> CoreResult<Option<Manifest>> {
        let value = self.entries.get_text(account)?;
        Ok(value.and_then(|value| Manifest::parse(value.expose())))
    }

    /// Removes the remaining parts of a secret that lost some of them.
    ///
    /// Must run before the account entry changes: [`Self::clear_slot`] does not see
    /// parts behind a gap, and an interruption can only be recovered from while the
    /// manifest exists. The secret is unreadable already, so nothing is lost.
    fn clear_incomplete_parts(&self, account: &str, manifest: &Manifest) -> CoreResult<()> {
        for index in 0..manifest.parts {
            let part_account = manifest.slot.part_account(account, index);
            if self.entries.get(&part_account)?.is_none() {
                for index in (0..manifest.parts.min(MAX_PARTS_TO_REMOVE)).rev() {
                    self.entries
                        .delete(&manifest.slot.part_account(account, index))?;
                }
                break;
            }
        }
        Ok(())
    }

    /// Removes every part in `slot`, up to the first gap.
    ///
    /// Parts are written in ascending and removed in descending order, so what an
    /// interruption leaves is always a run starting at 0 that this can find again.
    fn clear_slot(&self, account: &str, slot: Slot) -> CoreResult<()> {
        let mut count = 0;
        while self
            .entries
            .get(&slot.part_account(account, count))?
            .is_some()
        {
            count += 1;
        }
        for index in (0..count).rev() {
            self.entries.delete(&slot.part_account(account, index))?;
        }
        Ok(())
    }

    /// Removes parts that no manifest refers to. The secret itself is already in its
    /// final state, so a failure is only logged; the next change retries.
    fn clear_unused_slot(&self, account: &str, slot: Slot) {
        if let Err(err) = self.clear_slot(account, slot) {
            tracing::warn!(
                account = %account,
                error = %err,
                "failed to remove unused parts of a split secret"
            );
        }
    }

    fn write_parts(&self, account: &str, slot: Slot, secret: &SecretKey) -> CoreResult<Manifest> {
        let tag = Uuid::new_v4().simple().to_string();
        let max_part_units = self.max_units.saturating_sub(TAG_OVERHEAD_UNITS);
        let mut rest = secret.expose();
        let mut parts = 0;
        while !rest.is_empty() {
            let (part, remainder) = split_at_units(rest, max_part_units);
            let mut tagged = String::with_capacity(tag.len() + 1 + part.len());
            tagged.push_str(&tag);
            tagged.push(':');
            tagged.push_str(part);
            let part_account = slot.part_account(account, parts);
            self.entries
                .set(&part_account, &SecretKey::new(tagged))
                .map_err(|err| match err {
                    // Report the limit for the name that the user can change.
                    CoreError::SecretAccountTooLong { max_bytes } => {
                        let suffix_bytes = part_account.len() - account.len();
                        CoreError::SecretAccountTooLong {
                            max_bytes: max_bytes.saturating_sub(suffix_bytes),
                        }
                    }
                    err => err,
                })?;
            parts += 1;
            rest = remainder;
        }
        Ok(Manifest { slot, tag, parts })
    }

    fn set_split(
        &self,
        account: &str,
        secret: &SecretKey,
        old_slot: Option<Slot>,
    ) -> CoreResult<()> {
        let (new_slot, unused_slot) = match old_slot {
            Some(Slot::A) => (Slot::B, Slot::A),
            Some(Slot::B) | None => (Slot::A, Slot::B),
        };

        self.clear_slot(account, new_slot)?;
        let committed = self
            .write_parts(account, new_slot, secret)
            .and_then(|manifest| self.entries.set(account, &manifest.encode()));
        if let Err(err) = committed {
            self.clear_unused_slot(account, new_slot);
            return Err(err);
        }
        self.clear_unused_slot(account, unused_slot);
        Ok(())
    }
}

impl SecretStore for SplitSecretStore<'_> {
    /// Returns `None` for a split secret whose parts were removed or replaced from
    /// outside, as for a credential that was removed: it can only be entered again,
    /// and an error would also block the MCP edits and deletions that repair it.
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let _shared = ENTRY_LOCK.read().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..MAX_READ_ATTEMPTS {
            let Some(value) = self.entries.get(account)? else {
                return Ok(None);
            };
            if !value.expose().starts_with(MANIFEST_PREFIX) {
                return Ok(Some(value));
            }
            if let Some(manifest) = Manifest::parse(value.expose())
                && let Some(secret) = self.read_parts(account, &manifest)?
            {
                return Ok(Some(secret));
            }
            if self.entries.get(account)?.as_ref() == Some(&value) {
                break;
            }
        }
        tracing::warn!(
            account = %account,
            "parts of a split secret are missing; it must be entered again"
        );
        Ok(None)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        let _exclusive = ENTRY_LOCK.write().unwrap_or_else(PoisonError::into_inner);
        // A failed read must stop here: guessing could overwrite the parts in use.
        let current = self.current_manifest(account)?;
        if let Some(manifest) = &current {
            self.clear_incomplete_parts(account, manifest)?;
        }
        let value = secret.expose();
        // A secret that looks like a manifest is split so that it reads back verbatim.
        if value.encode_utf16().count() > self.max_units || value.starts_with(MANIFEST_PREFIX) {
            return self.set_split(account, secret, current.map(|manifest| manifest.slot));
        }
        self.entries.set(account, secret)?;
        for slot in Slot::ALL {
            self.clear_unused_slot(account, slot);
        }
        Ok(())
    }

    /// Removes the account entry before the parts of a readable secret, so that it is
    /// unreadable from then on. An error after that means that parts remain; deleting
    /// again removes them.
    fn delete(&self, account: &str) -> CoreResult<()> {
        let _exclusive = ENTRY_LOCK.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(manifest) = self.current_manifest(account)? {
            self.clear_incomplete_parts(account, &manifest)?;
        }
        self.entries.delete(account)?;
        for slot in Slot::ALL {
            self.clear_slot(account, slot)?;
        }
        Ok(())
    }
}

/// Maps a value that exceeds a platform length limit to an error that says so.
pub(crate) fn too_long(what: &str, limit: u32) -> CoreError {
    CoreError::SecretTooLong(format!(
        "{what} exceeds the limit of {limit} in the OS credential store; use a shorter value"
    ))
}

fn untagged<'p>(part: &'p SecretKey, tag: &str) -> Option<&'p str> {
    part.expose().strip_prefix(tag)?.strip_prefix(':')
}

/// Splits `text` after as many whole characters as fit in `max_units` UTF-16 units,
/// but at least one so that callers always advance.
fn split_at_units(text: &str, max_units: usize) -> (&str, &str) {
    let mut units = 0;
    for (offset, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max_units && offset > 0 {
            return text.split_at(offset);
        }
    }
    (text, "")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::secrets::MemorySecretStore;

    const MAX_UNITS: usize = 1280;
    const ACCOUNT: &str = "mcp:srv:header:Authorization";

    /// In-memory credentials with the Windows size limit. Once `budget` mutations
    /// have succeeded, all later ones fail, as if the process had been interrupted.
    struct LimitedEntries {
        entries: MemorySecretStore,
        budget: Mutex<usize>,
    }

    impl LimitedEntries {
        fn new() -> Self {
            Self {
                entries: MemorySecretStore::new(),
                budget: Mutex::new(usize::MAX),
            }
        }

        fn allow_mutations(&self, count: usize) {
            *self.budget.lock().unwrap() = count;
        }

        fn spend(&self) -> CoreResult<()> {
            let mut budget = self.budget.lock().unwrap();
            *budget = budget
                .checked_sub(1)
                .ok_or_else(|| CoreError::SecretStoreUnavailable("interrupted".into()))?;
            Ok(())
        }
    }

    impl SecretStore for LimitedEntries {
        fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
            self.entries.get(account)
        }

        fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
            assert!(
                secret.expose().encode_utf16().count() <= MAX_UNITS,
                "an entry exceeds the platform limit"
            );
            self.spend()?;
            self.entries.set(account, secret)
        }

        fn delete(&self, account: &str) -> CoreResult<()> {
            self.spend()?;
            self.entries.delete(account)
        }
    }

    impl CredentialEntries for LimitedEntries {
        fn get_text(&self, account: &str) -> CoreResult<Option<SecretKey>> {
            self.get(account)
        }
    }

    fn long(fill: &str, units: usize) -> SecretKey {
        SecretKey::new(fill.repeat(units))
    }

    fn read(entries: &LimitedEntries) -> Option<SecretKey> {
        SplitSecretStore::new(entries, MAX_UNITS)
            .get(ACCOUNT)
            .unwrap()
    }

    #[test]
    fn values_round_trip_around_the_limit_and_delete_leaves_nothing() {
        let secrets = [
            long("x", MAX_UNITS),
            long("x", MAX_UNITS + 1),
            long("x", 4096),
            // Two UTF-16 units and four UTF-8 bytes each, at an odd offset.
            SecretKey::new(format!("x{}", "🔑".repeat(2000))),
            SecretKey::new(format!("{MANIFEST_PREFIX}a:tag:1")),
            SecretKey::new(""),
        ];
        let entries = LimitedEntries::new();
        let store = SplitSecretStore::new(&entries, MAX_UNITS);
        for secret in &secrets {
            store.set(ACCOUNT, secret).unwrap();
            assert!(store.get(ACCOUNT).unwrap().as_ref() == Some(secret));
        }
        for secret in &secrets {
            store.set(ACCOUNT, secret).unwrap();
            store.delete(ACCOUNT).unwrap();
            assert!(store.get(ACCOUNT).unwrap().is_none());
            assert!(entries.entries.is_empty(), "delete left entries behind");
        }
    }

    #[test]
    fn short_values_stay_in_one_plain_entry() {
        let entries = LimitedEntries::new();
        let store = SplitSecretStore::new(&entries, MAX_UNITS);
        store.set(ACCOUNT, &long("x", 4096)).unwrap();
        store.set(ACCOUNT, &SecretKey::new("short")).unwrap();
        assert_eq!(entries.entries.accounts(), [ACCOUNT]);
        assert_eq!(
            entries.get(ACCOUNT).unwrap().unwrap().expose(),
            "short",
            "existing single entries must stay compatible"
        );
    }

    /// Interrupts every change after each possible number of steps.
    #[test]
    fn interrupted_changes_expose_only_the_old_or_the_new_secret() {
        let old_values = [
            None,
            Some(SecretKey::new("old")),
            Some(long("o", 4096)),
            Some(long("o", 9000)),
        ];
        let new_values = [None, Some(SecretKey::new("new")), Some(long("n", 6000))];
        for old in &old_values {
            for new in &new_values {
                let mut steps = 0;
                loop {
                    let entries = LimitedEntries::new();
                    let store = SplitSecretStore::new(&entries, MAX_UNITS);
                    if let Some(old) = old {
                        store.set(ACCOUNT, old).unwrap();
                    }
                    entries.allow_mutations(steps);
                    let result = match new {
                        Some(new) => store.set(ACCOUNT, new),
                        None => store.delete(ACCOUNT),
                    };
                    let interrupted = *entries.budget.lock().unwrap() == 0;
                    let visible = read(&entries);
                    assert!(
                        visible == *old || visible == *new,
                        "step {steps} exposed a secret that was never stored"
                    );
                    if result.is_ok() {
                        assert!(visible == *new, "step {steps} reported a false success");
                    } else if new.is_some() {
                        assert!(visible == *old, "a failed set must keep the old secret");
                    }

                    // Whatever was left behind, the next change recovers from it.
                    entries.allow_mutations(usize::MAX);
                    let next = long("z", 3000);
                    store.set(ACCOUNT, &next).unwrap();
                    assert!(read(&entries) == Some(next));
                    store.delete(ACCOUNT).unwrap();
                    assert!(entries.entries.is_empty(), "step {steps} leaked entries");

                    if !interrupted {
                        break;
                    }
                    steps += 1;
                }
            }
        }
    }

    #[test]
    fn missing_or_foreign_parts_are_never_returned() {
        let entries = LimitedEntries::new();
        let store = SplitSecretStore::new(&entries, MAX_UNITS);
        store.set(ACCOUNT, &long("x", 4096)).unwrap();
        let second_part = Slot::A.part_account(ACCOUNT, 1);

        let foreign = SecretKey::new(format!("{}:other", Uuid::new_v4().simple()));
        entries.set(&second_part, &foreign).unwrap();
        assert!(read(&entries).is_none());
        entries.delete(&second_part).unwrap();
        assert!(read(&entries).is_none());

        store.set(ACCOUNT, &long("y", 4096)).unwrap();
        assert!(read(&entries) == Some(long("y", 4096)));
    }

    /// Removes each part in turn from outside, then interrupts every kind of change
    /// after each possible number of steps and repeats it.
    #[test]
    fn parts_behind_a_gap_are_removed_by_every_change() {
        let changes = [None, Some(SecretKey::new("new")), Some(long("n", 6000))];
        for change in &changes {
            for gap in 0..4 {
                let mut steps = 0;
                loop {
                    let entries = LimitedEntries::new();
                    let store = SplitSecretStore::new(&entries, MAX_UNITS);
                    store.set(ACCOUNT, &long("o", 4096)).unwrap();
                    assert_eq!(entries.entries.len(), 5, "a manifest and four parts");
                    entries.delete(&Slot::A.part_account(ACCOUNT, gap)).unwrap();

                    let apply = || match change {
                        Some(secret) => store.set(ACCOUNT, secret),
                        None => store.delete(ACCOUNT),
                    };
                    entries.allow_mutations(steps);
                    let _ = apply();
                    let interrupted = *entries.budget.lock().unwrap() == 0;
                    entries.allow_mutations(usize::MAX);
                    if interrupted {
                        apply().unwrap();
                    }

                    assert!(read(&entries) == *change);
                    for account in entries.entries.accounts() {
                        let value = entries.get(&account).unwrap().unwrap();
                        assert!(
                            !value.expose().contains("ooo"),
                            "gap {gap}, step {steps}: {account} holds a piece of the old secret"
                        );
                    }
                    store.delete(ACCOUNT).unwrap();
                    assert!(entries.entries.is_empty(), "delete left entries behind");

                    if !interrupted {
                        break;
                    }
                    steps += 1;
                }
            }
        }
    }

    #[test]
    fn a_damaged_part_count_does_not_block_deleting() {
        let entries = LimitedEntries::new();
        let manifest = Manifest {
            slot: Slot::A,
            tag: "tag".to_owned(),
            parts: usize::MAX,
        };
        entries.set(ACCOUNT, &manifest.encode()).unwrap();
        SplitSecretStore::new(&entries, MAX_UNITS)
            .delete(ACCOUNT)
            .unwrap();
        assert!(entries.entries.is_empty());
    }

    #[test]
    fn concurrent_updates_never_mix() {
        let entries = LimitedEntries::new();
        SplitSecretStore::new(&entries, MAX_UNITS)
            .set(ACCOUNT, &long("a", 4000))
            .unwrap();
        std::thread::scope(|scope| {
            for fill in ["a", "b"] {
                let entries = &entries;
                scope.spawn(move || {
                    for _ in 0..50 {
                        SplitSecretStore::new(entries, MAX_UNITS)
                            .set(ACCOUNT, &long(fill, 4000))
                            .unwrap();
                    }
                });
            }
            for _ in 0..200 {
                let secret = read(&entries).expect("a secret is always stored");
                assert!(secret == long("a", 4000) || secret == long("b", 4000));
            }
        });
    }
}
