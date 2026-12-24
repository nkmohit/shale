//! The change log: which files there are, how they follow each other, and what
//! the author of each one knew.
//!
//! # Rules of the log
//!
//! **Who writes what.** A device adds files only to the directory of its own
//! device id. A file never changes after it was written, and its name contains a
//! random id, so two files never share a name, whatever their number is. A
//! database that was restored or copied takes a new device id. It may still
//! upload files of its old id that it had already sealed, because every copy of
//! the database holds the same bytes for them.
//!
//! **What a file says.** It names the file before it in the same log
//! (`previous`) and the newest file of every other log that its author had
//! applied (`seen`). Both come with some of the files before them and with the
//! numbers its author could not read. Together they say exactly what the author
//! knew. Clocks never decide that.
//!
//! **A double number.** The number only gives the position in a log. If two
//! copies of one database continued the same log unnoticed, two files have the
//! same number and follow the same file. Both are read. From there on the log
//! has two branches, and knowing one of them says nothing about the other. Local
//! bookkeeping calls an unbranched part of a log a *chain*.
//!
//! **A gap.** A file waits until everything it builds on has been applied, so in
//! the normal case causes come before effects. A file that is missing or damaged
//! holds up its followers for [`super::LONG_WAIT_MICROS`] at most. After that
//! they are applied without it, this device says in its own files that it does
//! not know the missing one, and the file is still applied if it turns up. The
//! order in which files are applied makes no difference to the result.
//!
//! **An unknown entry.** A file with content this build cannot understand comes
//! from a newer version and is treated like a damaged one until an update. A
//! change whose chat or parent message is not here is noted in `sync_records` as
//! absent, and its content is fetched from the log again once it has a place.
//! It never stops the log.
//!
//! **Values.** The change with the highest [`Version`] wins. An author always
//! picks a higher one than any it knew.
//!
//! **Deletions.** A deletion covers the changes its author knew and nothing else.
//! A record is gone if its winning change is covered. A chat is gone if the
//! winning changes of all of its parts are, so one unknown message, rename or
//! edit keeps the whole chat. Its other parts are then fetched from the log. The
//! one exception is a chat that only lost its folder, because deleting a folder
//! does that to every chat in it.
//!
//! **Restored backups.** What a restored database had not sent yet when it was
//! first opened is marked with the point at which the backup was made
//! ([`Restored`]). The computer that made the backup had that content too, so
//! whoever knows what this computer did afterwards also knows the later fate of
//! that content. Nothing else in a restored database is treated as known. A row
//! that such a database lacks may be damage, so it is fetched from the log again
//! and never sent as a deletion.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::records::{RecordKey, RecordKind};
use super::state::{ChangeOp, Version};
use crate::error::StoreResult;
use crate::repo;

/// How many files directly before one are always named in its lineage.
const NEAR_ANCESTORS: i64 = 8;

/// A file and what is known about those before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tip {
    pub(crate) device: String,
    /// Number and id of the file itself, then of some files before it, newest
    /// first and further apart the older they are. They tell a reader that lacks
    /// some of them where the log belongs.
    pub(crate) lineage: Vec<(i64, String)>,
    /// Ranges of numbers up to this file that its reader could not read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) missing: Vec<(i64, i64)>,
}

/// State of a database at the time a backup of it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Restored {
    pub(crate) device: String,
    /// Newest file it had written by then.
    pub(crate) after: Option<String>,
}

/// Everything the author of a file had applied before writing it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Causes {
    pub(crate) previous: Option<Tip>,
    pub(crate) seen: Vec<Tip>,
}

impl Causes {
    pub(crate) fn tips(&self) -> impl Iterator<Item = &Tip> {
        self.previous.iter().chain(&self.seen)
    }
}

/// One append-only file of the change log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Segment {
    pub(crate) version: u32,
    pub(crate) device_id: String,
    pub(crate) seq: i64,
    /// Also part of the file name.
    pub(crate) file_id: String,
    pub(crate) causes: Causes,
    /// Set if the file holds what a restored database had not sent yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) restored_from: Option<Restored>,
    pub(crate) ops: Vec<ChangeOp>,
}

/// Position of a file in the local picture of the logs. Chain 0 stands for a file
/// whose place is still being worked out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    chain: i64,
    seq: i64,
}

/// A file that others build on and that is not here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FileRef {
    pub(crate) device: String,
    pub(crate) seq: i64,
    pub(crate) file_id: String,
}

fn place_of(conn: &Connection, file_id: &str) -> StoreResult<Option<Place>> {
    Ok(conn
        .prepare_cached("SELECT chain, seq FROM sync_files WHERE file_id = ?1")?
        .query_row(params![file_id], |r| {
            Ok(Place {
                chain: r.get(0)?,
                seq: r.get(1)?,
            })
        })
        .optional()?)
}

pub(crate) fn is_applied(conn: &Connection, file_id: &str) -> StoreResult<bool> {
    Ok(place_of(conn, file_id)?.is_some())
}

/// Where a chain branched off, or `None` if it starts with the first file.
fn parent_of(conn: &Connection, chain: i64) -> StoreResult<Option<Place>> {
    let (parent, seq): (Option<i64>, i64) = conn
        .prepare_cached("SELECT parent_chain, parent_seq FROM sync_chains WHERE chain = ?1")?
        .query_row(params![chain], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(parent.map(|chain| Place { chain, seq }))
}

/// The parts of all chains that lead to `place`, as `(chain, first, last)`.
fn path_to(conn: &Connection, place: Place) -> StoreResult<Vec<(i64, i64, i64)>> {
    let mut path = Vec::new();
    let mut at = Some(place);
    while let Some(Place { chain, seq }) = at {
        let parent = parent_of(conn, chain)?;
        path.push((chain, parent.map_or(0, |p| p.seq) + 1, seq));
        // A chain never holds files at or before the place where it starts.
        at = parent;
    }
    Ok(path)
}

/// Whether `later` was written by an author that had written `earlier` before.
pub(crate) fn follows(conn: &Connection, later: &str, earlier: &str) -> StoreResult<bool> {
    let (Some(later), Some(earlier)) = (place_of(conn, later)?, place_of(conn, earlier)?) else {
        return Ok(false);
    };
    Ok(path_to(conn, later)?.iter().any(|(chain, first, last)| {
        *chain == earlier.chain && (*first..=*last).contains(&earlier.seq)
    }))
}

fn first_applied(conn: &Connection, lineage: &[(i64, String)]) -> StoreResult<Option<Place>> {
    for (_, file_id) in lineage {
        if let Some(place) = place_of(conn, file_id)? {
            return Ok(Some(place));
        }
    }
    Ok(None)
}

fn newest_in_chain(conn: &Connection, chain: i64) -> StoreResult<i64> {
    Ok(conn
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM sync_files WHERE chain = ?1")?
        .query_row(params![chain], |r| r.get(0))?)
}

fn new_chain(conn: &Connection, parent: Option<Place>) -> StoreResult<i64> {
    conn.execute(
        "INSERT INTO sync_chains (parent_chain, parent_seq) VALUES (?1, ?2)",
        params![parent.map(|p| p.chain), parent.map_or(0, |p| p.seq)],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Describes the newest file of a chain for use in a file of this device.
fn tip(conn: &Connection, place: Place, device: String) -> StoreResult<Tip> {
    let path = path_to(conn, place)?;
    let mut lineage = Vec::new();
    let mut offset = 0;
    loop {
        // The first file is always named, so that a reader who has it can tell.
        let seq = (place.seq - offset).max(1);
        if let Some((chain, ..)) = path
            .iter()
            .find(|(_, first, last)| (*first..=*last).contains(&seq))
        {
            let id: Option<String> = conn
                .prepare_cached(
                    "SELECT file_id FROM sync_files WHERE chain = ?1 AND seq = ?2
                     UNION ALL
                     SELECT file_id FROM sync_missing
                     WHERE chain = ?1 AND seq = ?2 AND file_id NOT LIKE '%:%'",
                )?
                .query_row(params![chain, seq], |r| r.get(0))
                .optional()?;
            lineage.extend(id.map(|id| (seq, id)));
        }
        if seq == 1 {
            break;
        }
        offset = if offset < NEAR_ANCESTORS {
            offset + 1
        } else {
            offset * 2
        };
    }

    let mut numbers = Vec::new();
    for (chain, first, last) in &path {
        let mut stmt = conn.prepare_cached(
            "SELECT seq FROM sync_missing WHERE chain = ?1 AND seq BETWEEN ?2 AND ?3",
        )?;
        for seq in stmt.query_map(params![chain, first, last], |r| r.get::<_, i64>(0))? {
            numbers.push(seq?);
        }
    }
    numbers.sort_unstable();
    let mut missing: Vec<(i64, i64)> = Vec::new();
    for seq in numbers {
        match missing.last_mut() {
            Some((_, last)) if *last + 1 >= seq => *last = seq,
            _ => missing.push((seq, seq)),
        }
    }
    Ok(Tip {
        device,
        lineage,
        missing,
    })
}

/// Newest file written under `device_id`, sent or not.
pub(crate) fn newest_file(conn: &Connection, device_id: &str) -> StoreResult<Option<FileRef>> {
    Ok(conn
        .query_row(
            "SELECT seq, file_id FROM sync_files WHERE device_id = ?1 ORDER BY seq DESC LIMIT 1",
            params![device_id],
            |r| {
                Ok(FileRef {
                    device: device_id.to_owned(),
                    seq: r.get(0)?,
                    file_id: r.get(1)?,
                })
            },
        )
        .optional()?)
}

/// Newest applied file of every chain.
pub(crate) fn newest_files(conn: &Connection) -> StoreResult<Vec<FileRef>> {
    let mut stmt = conn.prepare(
        "SELECT f.device_id, f.seq, f.file_id FROM sync_files AS f
         JOIN (SELECT chain, MAX(seq) AS seq FROM sync_files GROUP BY chain) AS newest
           ON newest.chain = f.chain AND newest.seq = f.seq
         ORDER BY f.device_id, f.seq, f.file_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(FileRef {
            device: r.get(0)?,
            seq: r.get(1)?,
            file_id: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What this device knows at the moment, for the next file it writes.
pub(crate) fn current_causes(conn: &Connection, own_id: &str) -> StoreResult<Causes> {
    let own = newest_file(conn, own_id)?;
    let mut causes = Causes::default();
    for file in newest_files(conn)? {
        let Some(place) = place_of(conn, &file.file_id)? else {
            continue;
        };
        let is_own = own.as_ref() == Some(&file);
        let tip = tip(conn, place, file.device)?;
        if is_own {
            causes.previous = Some(tip);
        } else {
            causes.seen.push(tip);
        }
    }
    Ok(causes)
}

/// Files that `causes` names and that `conn` neither holds nor gave up on.
pub(crate) fn missing_causes(conn: &Connection, causes: &Causes) -> StoreResult<Vec<FileRef>> {
    let mut missing = Vec::new();
    for tip in causes.tips() {
        let Some((seq, file_id)) = tip.lineage.first() else {
            continue;
        };
        let given_up: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_missing WHERE file_id = ?1 AND given_up = 1)",
            params![file_id],
            |r| r.get(0),
        )?;
        if !given_up && !is_applied(conn, file_id)? {
            missing.push(FileRef {
                device: tip.device.clone(),
                seq: *seq,
                file_id: file_id.clone(),
            });
        }
    }
    Ok(missing)
}

/// Enters a file into the local picture of the logs. Returns whether it came
/// after files that build on it, so that what the authors of other files knew
/// looks different now.
pub(crate) fn add_file(conn: &Connection, segment: &Segment) -> StoreResult<bool> {
    let causes = &segment.causes;
    let previous = causes
        .previous
        .as_ref()
        .and_then(|tip| tip.lineage.first())
        .map(|(_, id)| id);
    let follows_a_gap = match previous {
        Some(previous) => !is_applied(conn, previous)?,
        None => false,
    };
    let keep_causes = follows_a_gap || segment.ops.iter().any(|op| op.deleted);
    conn.execute(
        "INSERT INTO sync_files
             (file_id, device_id, seq, chain, previous_id, restored_from, causes)
         VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
        params![
            segment.file_id,
            segment.device_id,
            segment.seq,
            previous,
            segment
                .restored_from
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            keep_causes
                .then(|| serde_json::to_string(causes))
                .transpose()?
        ],
    )?;
    // Files that were applied over a gap may belong elsewhere than it seemed.
    let came_late: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_missing WHERE file_id = ?2 AND given_up = 1)
             OR (EXISTS(SELECT 1 FROM sync_missing
                        WHERE device_id = ?1 AND chain IS NOT NULL)
                 AND EXISTS(SELECT 1 FROM sync_files WHERE device_id = ?1 AND seq > ?3))",
        params![segment.device_id, segment.file_id, segment.seq],
        |r| r.get(0),
    )?;
    conn.execute(
        "DELETE FROM sync_missing WHERE file_id = ?1",
        params![segment.file_id],
    )?;
    if came_late {
        rebuild_chains(conn, &segment.device_id)?;
    } else {
        place_file(conn, &segment.device_id, segment.seq, &segment.file_id)?;
    }
    Ok(came_late)
}

/// Finds the place of a file. All files with a lower number must have theirs.
fn place_file(conn: &Connection, device_id: &str, seq: i64, file_id: &str) -> StoreResult<()> {
    let (previous, causes): (Option<String>, Option<String>) = conn
        .prepare_cached("SELECT previous_id, causes FROM sync_files WHERE file_id = ?1")?
        .query_row(params![file_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut lineage: Vec<(i64, String)> = previous.map(|id| (seq - 1, id)).into_iter().collect();
    let mut base = first_applied(conn, &lineage)?;
    if base.is_none()
        && !lineage.is_empty()
        && let Some(raw) = causes
    {
        let causes: Causes = repo::parse_json("sync file", &raw)?;
        lineage = causes.previous.map_or(lineage, |tip| tip.lineage);
        base = first_applied(conn, &lineage)?;
    }
    let chain = match base {
        Some(base) if newest_in_chain(conn, base.chain)? == base.seq => base.chain,
        base => new_chain(conn, base)?,
    };
    conn.prepare_cached("UPDATE sync_files SET chain = ?2 WHERE file_id = ?1")?
        .execute(params![file_id, chain])?;
    for gap in base.map_or(0, |base| base.seq) + 1..seq {
        // The number is known in any case, the id only if the lineage names it.
        let id = lineage.iter().find(|(at, _)| *at == gap);
        let id = id.map_or_else(|| format!("{chain}:{gap}"), |(_, id)| id.clone());
        conn.execute(
            "INSERT INTO sync_missing (file_id, device_id, seq, chain, since, given_up)
             VALUES (?1, ?2, ?3, ?4, ?5, 1)
             ON CONFLICT(file_id) DO UPDATE SET chain = excluded.chain, given_up = 1",
            params![
                id,
                device_id,
                gap,
                chain,
                chrono::Utc::now().timestamp_micros()
            ],
        )?;
    }
    Ok(())
}

/// Works out all places in one log again.
fn rebuild_chains(conn: &Connection, device_id: &str) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_chains
         WHERE chain IN (SELECT chain FROM sync_files WHERE device_id = ?1)",
        params![device_id],
    )?;
    conn.execute(
        "DELETE FROM sync_missing WHERE device_id = ?1 AND chain IS NOT NULL",
        params![device_id],
    )?;
    conn.execute(
        "UPDATE sync_files SET chain = 0 WHERE device_id = ?1",
        params![device_id],
    )?;
    let files: Vec<(i64, String)> = conn
        .prepare("SELECT seq, file_id FROM sync_files WHERE device_id = ?1 ORDER BY seq, file_id")?
        .query_map(params![device_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (seq, file_id) in files {
        place_file(conn, device_id, seq, &file_id)?;
    }
    Ok(())
}

/// A set of files, described by how far each chain is known.
#[derive(Debug, Default)]
pub(crate) struct Knowledge {
    newest: HashMap<i64, i64>,
    /// Files in between that are not known, as `(chain, first, last)`.
    gaps: Vec<(i64, i64, i64)>,
}

impl Knowledge {
    /// What the author of a file with these causes knew, as far as it can be
    /// told here. It is never overstated.
    pub(crate) fn of(conn: &Connection, causes: &Causes) -> StoreResult<Self> {
        let mut known = Self::default();
        for tip in causes.tips() {
            let Some(place) = first_applied(conn, &tip.lineage)? else {
                continue;
            };
            for (chain, first, last) in path_to(conn, place)? {
                let newest = known.newest.entry(chain).or_insert(last);
                *newest = last.max(*newest);
                for (from, to) in &tip.missing {
                    let (from, to) = (first.max(*from), last.min(*to));
                    if from <= to {
                        known.gaps.push((chain, from, to));
                    }
                }
            }
        }
        Ok(known)
    }

    fn contains(&self, place: Place) -> bool {
        self.newest
            .get(&place.chain)
            .is_some_and(|newest| place.seq <= *newest)
            && !self.gaps.iter().any(|(chain, from, to)| {
                *chain == place.chain && (*from..=*to).contains(&place.seq)
            })
    }

    pub(crate) fn knows(&self, conn: &Connection, file_id: &str) -> StoreResult<bool> {
        Ok(place_of(conn, file_id)?.is_some_and(|place| self.contains(place)))
    }

    /// Whether this includes something the computer that made a backup wrote
    /// after it. That was written with knowledge of all that the backup holds.
    fn went_past(&self, conn: &Connection, backup: &Restored) -> StoreResult<bool> {
        let start = match &backup.after {
            Some(after) => match place_of(conn, after)? {
                Some(place) => Some(place),
                None => return Ok(false),
            },
            None => None,
        };
        for (chain, newest) in &self.newest {
            let path = path_to(
                conn,
                Place {
                    chain: *chain,
                    seq: *newest,
                },
            )?;
            for (at, (part, first, last)) in path.iter().enumerate() {
                // Everything on this path after the backup was made.
                let from = match start {
                    None => *first,
                    Some(start)
                        if start.chain == *part && (*first..=*last).contains(&start.seq) =>
                    {
                        start.seq + 1
                    }
                    Some(start)
                        if path[at + 1..].iter().any(|(chain, first, last)| {
                            *chain == start.chain && (*first..=*last).contains(&start.seq)
                        }) =>
                    {
                        *first
                    }
                    Some(_) => continue,
                };
                let is_complete = !self
                    .gaps
                    .iter()
                    .any(|(chain, _, to)| chain == part && *to >= from);
                let exists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sync_files
                     WHERE chain = ?1 AND seq BETWEEN ?2 AND ?3 AND device_id = ?4)",
                    params![part, from, last, backup.device],
                    |r| r.get(0),
                )?;
                if exists && is_complete {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// A deletion found in the log and what its author knew.
pub(crate) struct Deletion {
    file_id: String,
    hlc: i64,
    known: Knowledge,
}

impl Deletion {
    /// Whether the author of the deletion knew this change.
    fn covers(&self, conn: &Connection, version: &Version) -> StoreResult<bool> {
        if version.file_id == self.file_id {
            return Ok(version.hlc < self.hlc);
        }
        if self.known.knows(conn, &version.file_id)? {
            return Ok(true);
        }
        let backup: Option<Option<String>> = conn
            .prepare_cached("SELECT restored_from FROM sync_files WHERE file_id = ?1")?
            .query_row(params![version.file_id], |r| r.get(0))
            .optional()?;
        match backup.flatten() {
            Some(raw) => {
                let backup: Restored = repo::parse_json("sync backup", &raw)?;
                self.known.went_past(conn, &backup)
            }
            None => Ok(false),
        }
    }
}

pub(crate) fn add_deletion(
    conn: &Connection,
    key: &RecordKey,
    version: &Version,
) -> StoreResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO sync_deletions (kind, id, file_id, hlc) VALUES (?1, ?2, ?3, ?4)",
        params![key.kind.as_str(), key.id, version.file_id, version.hlc],
    )?;
    Ok(())
}

/// Every deletion of a record.
pub(crate) fn deletions_of(conn: &Connection, key: &RecordKey) -> StoreResult<Vec<Deletion>> {
    let rows: Vec<(String, i64, Option<String>)> = conn
        .prepare_cached(
            "SELECT d.file_id, d.hlc, f.causes FROM sync_deletions AS d
             JOIN sync_files AS f ON f.file_id = d.file_id
             WHERE d.kind = ?1 AND d.id = ?2",
        )?
        .query_map(params![key.kind.as_str(), key.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (file_id, hlc, causes) in rows {
        let causes: Causes = match causes {
            Some(raw) => repo::parse_json("sync file", &raw)?,
            None => Causes::default(),
        };
        let mut known = Knowledge::of(conn, &causes)?;
        // The deletion itself is something its author wrote.
        if let Some(place) = place_of(conn, &file_id)? {
            let newest = known.newest.entry(place.chain).or_insert(place.seq);
            *newest = place.seq.max(*newest);
        }
        out.push(Deletion {
            file_id,
            hlc,
            known,
        });
    }
    Ok(out)
}

/// Whether the author of one of the deletions knew this change.
pub(crate) fn is_covered(
    conn: &Connection,
    deletions: &[Deletion],
    version: &Version,
) -> StoreResult<bool> {
    for deletion in deletions {
        if deletion.covers(conn, version)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every record that was ever deleted.
pub(crate) fn deleted_keys(conn: &Connection) -> StoreResult<Vec<RecordKey>> {
    let mut stmt = conn.prepare("SELECT DISTINCT kind, id FROM sync_deletions")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let kind = RecordKind::parse(&r.get::<_, String>(0)?)?;
        out.push(RecordKey::new(kind, r.get::<_, String>(1)?));
    }
    Ok(out)
}

/// A file that is waited for.
#[derive(Debug, Clone)]
pub(crate) struct MissingFile {
    pub(crate) device: String,
    pub(crate) since: i64,
    /// Files that build on it were applied without it.
    pub(crate) given_up: bool,
}

pub(crate) fn missing_files(conn: &Connection) -> StoreResult<BTreeMap<String, MissingFile>> {
    let mut stmt = conn.prepare("SELECT file_id, device_id, since, given_up FROM sync_missing")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            MissingFile {
                device: r.get(1)?,
                since: r.get(2)?,
                given_up: r.get(3)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Notes since when files have been missing.
pub(crate) fn note_missing<'a>(
    conn: &Connection,
    files: impl Iterator<Item = &'a FileRef>,
    now: i64,
) -> StoreResult<()> {
    for file in files {
        conn.execute(
            "INSERT OR IGNORE INTO sync_missing (file_id, device_id, seq, chain, since, given_up)
             VALUES (?1, ?2, ?3, NULL, ?4, 0)",
            params![file.file_id, file.device, file.seq, now],
        )?;
    }
    Ok(())
}

/// Lets files that build on `file_id` be applied without it.
pub(crate) fn give_up(conn: &Connection, file_id: &str) -> StoreResult<()> {
    conn.execute(
        "UPDATE sync_missing SET given_up = 1 WHERE file_id = ?1",
        params![file_id],
    )?;
    Ok(())
}

/// Forgets a file that nothing waits for any more.
pub(crate) fn forget_missing(conn: &Connection, file_id: &str) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_missing WHERE file_id = ?1 AND given_up = 0",
        params![file_id],
    )?;
    Ok(())
}
