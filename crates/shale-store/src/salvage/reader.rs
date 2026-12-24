//! Reads the rows of a damaged table and of its indexes.
//!
//! SQLite reports an error at a damaged page, but not when a single rowid is
//! wrong or when a page holds the rows of another one. A rowid out of order
//! therefore never ends a scan here, and never decides where reading resumes.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row, Statement};

use super::readable;
use crate::error::StoreResult;

/// Tries per table that may hit damage, which take a few seconds in total. In a
/// larger damaged area, rows are then looked up through the indexes only.
const FAILED_TRIES_LIMIT: u32 = 20_000;

/// Rows or index entries per table that may be read again. Damaged tree links can
/// lead back to the same pages over and over.
const REPEATS_LIMIT: u32 = 100_000;

/// A larger range of unread rowids is not halved, because almost all tries would
/// fall far behind the last row.
const WIDE_GAP: i64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Up,
    Down,
}

impl Direction {
    /// Whether `rowid` comes after `other` in this direction.
    const fn is_after(self, rowid: i64, other: i64) -> bool {
        match self {
            Self::Up => rowid > other,
            Self::Down => rowid < other,
        }
    }
}

/// How far a scan came.
struct Scan {
    /// The last rowid that was in order and within the requested range.
    last: Option<i64>,
    /// `false` if the scan ended at a damaged place.
    reached_end: bool,
}

/// Rowids that were not read yet, ordered by size.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Gap {
    size: u64,
    first: i64,
    last: i64,
}

fn push_gap(gaps: &mut BinaryHeap<Gap>, first: i64, last: i64) {
    if first <= last {
        gaps.push(Gap {
            size: last.abs_diff(first),
            first,
            last,
        });
    }
}

/// Reads one table in rowid order, without indexes.
pub(super) struct TableReader<'conn> {
    up: Statement<'conn>,
    down: Statement<'conn>,
    /// Rowids of all rows that were read, as stored. A damaged one can be wrong.
    read: BTreeSet<i64>,
    /// `false` once a scan met an error or a rowid out of order.
    undamaged: bool,
    failed_tries_left: u32,
    repeats_left: u32,
}

impl<'conn> TableReader<'conn> {
    /// Returns `None` if the schema entry of the table is damaged. Rows are passed
    /// on with the rowid in column 0, followed by `column_list`.
    pub(super) fn new(
        source: &'conn Connection,
        table: &str,
        column_list: &str,
    ) -> StoreResult<Option<Self>> {
        // `NOT INDEXED` keeps damaged indexes out of the query plan.
        let prepare = |range_and_order: &str| {
            readable(source.prepare(&format!(
                "SELECT rowid, {column_list} FROM {table} NOT INDEXED WHERE {range_and_order}"
            )))
        };
        let up = prepare("rowid >= ?1 ORDER BY rowid")?;
        let down = prepare("rowid <= ?1 ORDER BY rowid DESC")?;
        Ok(up.zip(down).map(|(up, down)| Self {
            up,
            down,
            read: BTreeSet::new(),
            undamaged: true,
            failed_tries_left: FAILED_TRIES_LIMIT,
            repeats_left: REPEATS_LIMIT,
        }))
    }

    /// Whether the whole table was read without an error, in the right order.
    pub(super) const fn is_undamaged(&self) -> bool {
        self.undamaged
    }

    pub(super) fn has_read(&self, rowid: i64) -> bool {
        self.read.contains(&rowid)
    }

    /// Calls `on_row` for each row that can be reached, some of them repeatedly.
    ///
    /// `highest_rowid` is where the table ends, if that is known. Errors that are
    /// not caused by damage, and errors from `on_row`, are returned.
    pub(super) fn read_all(
        &mut self,
        highest_rowid: Option<i64>,
        on_row: &mut dyn FnMut(&Row<'_>) -> StoreResult<()>,
    ) -> StoreResult<()> {
        let from_start = self.scan(Direction::Up, i64::MIN, i64::MAX, on_row)?;
        self.undamaged &= from_start.reached_end;
        if self.undamaged {
            return Ok(());
        }
        if !from_start.reached_end {
            self.scan(Direction::Down, i64::MAX, i64::MIN, on_row)?;
        }
        self.read_gaps(highest_rowid.unwrap_or(i64::MAX), on_row)
    }

    /// Reads the row with this rowid. Returns whether there is one.
    pub(super) fn read_one(
        &mut self,
        rowid: i64,
        on_row: &mut dyn FnMut(&Row<'_>) -> StoreResult<()>,
    ) -> StoreResult<bool> {
        let mut rows = self.up.query([rowid])?;
        match readable(rows.next())?.flatten() {
            Some(row) if row.get::<_, i64>(0)? == rowid => {
                self.read.insert(rowid);
                on_row(row)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Reads from `start` until damage, the end of the table, or a row behind
    /// `end` that was already read.
    fn scan(
        &mut self,
        direction: Direction,
        start: i64,
        end: i64,
        on_row: &mut dyn FnMut(&Row<'_>) -> StoreResult<()>,
    ) -> StoreResult<Scan> {
        let statement = match direction {
            Direction::Up => &mut self.up,
            Direction::Down => &mut self.down,
        };
        let mut last = None;
        let mut rows = statement.query([start])?;
        let reached_end = loop {
            let Some(next) = readable(rows.next())? else {
                break false;
            };
            let Some(row) = next else {
                break true;
            };
            let rowid: i64 = row.get(0)?;
            let is_new = self.read.insert(rowid);
            let is_behind_end = direction.is_after(rowid, end);
            if is_behind_end && !is_new {
                break true;
            }
            // Two different rows can have the same rowid if one is damaged, so
            // `on_row` has to see repeated ones too.
            on_row(row)?;
            if !is_new {
                if self.repeats_left == 0 {
                    break false;
                }
                self.repeats_left -= 1;
            }
            let in_order = last.map_or(!direction.is_after(start, rowid), |last| {
                direction.is_after(rowid, last)
            });
            if !in_order {
                self.undamaged = false;
            } else if !is_behind_end {
                last = Some(rowid);
            }
        };
        Ok(Scan { last, reached_end })
    }

    /// Tries the rowids between the rows that were read, in halves and largest
    /// range first, so that readable rows between two damaged places are found.
    ///
    /// Every try closes a part of a gap or counts as failed, so this ends.
    fn read_gaps(
        &mut self,
        highest_rowid: i64,
        on_row: &mut dyn FnMut(&Row<'_>) -> StoreResult<()>,
    ) -> StoreResult<()> {
        let mut gaps = BinaryHeap::new();
        // SQLite assigns positive rowids.
        let mut next = Some(1);
        for &rowid in self.read.range(1..) {
            if let Some(first) = next {
                push_gap(&mut gaps, first, rowid - 1);
            }
            next = rowid.checked_add(1);
        }
        if let Some(first) = next {
            push_gap(&mut gaps, first, highest_rowid);
        }

        while self.failed_tries_left > 0
            && let Some(Gap { first, last, .. }) = gaps.pop()
        {
            if last - first >= WIDE_GAP {
                self.narrow_wide_gap(first, last, &mut gaps, on_row)?;
                continue;
            }
            let middle = first + (last - first) / 2;
            let up = self.scan(Direction::Up, middle, last, on_row)?;
            if !up.reached_end {
                self.count_try(&up);
                if let Some(next) = up.last.unwrap_or(middle).checked_add(1) {
                    push_gap(&mut gaps, next, last);
                }
            }
            if middle > first {
                let down = self.scan(Direction::Down, middle - 1, first, on_row)?;
                if !down.reached_end {
                    self.count_try(&down);
                    push_gap(&mut gaps, first, down.last.unwrap_or(middle - 1) - 1);
                }
            }
        }
        Ok(())
    }

    /// Looks for the end of the rows at doubling distances from `first`. If there
    /// is none, only the beginning of the gap is searched further.
    fn narrow_wide_gap(
        &mut self,
        first: i64,
        last: i64,
        gaps: &mut BinaryHeap<Gap>,
        on_row: &mut dyn FnMut(&Row<'_>) -> StoreResult<()>,
    ) -> StoreResult<()> {
        let mut distance = WIDE_GAP;
        while let Some(start) = first.checked_add(distance).filter(|start| *start <= last) {
            let up = self.scan(Direction::Up, start, last, on_row)?;
            if up.reached_end || up.last.is_some() {
                push_gap(gaps, first, start - 1);
                if !up.reached_end
                    && let Some(next) = up.last.and_then(|read| read.checked_add(1))
                {
                    push_gap(gaps, next, last);
                }
                return Ok(());
            }
            self.count_try(&up);
            distance = distance.saturating_mul(2);
        }
        push_gap(gaps, first, first + (WIDE_GAP - 1));
        Ok(())
    }

    const fn count_try(&mut self, scan: &Scan) {
        if scan.last.is_none() {
            self.failed_tries_left = self.failed_tries_left.saturating_sub(1);
        }
    }
}

/// Content of a key column, for comparisons only.
pub(super) fn key_bytes(value: ValueRef<'_>) -> Vec<u8> {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.to_vec(),
        ValueRef::Integer(number) => number.to_string().into_bytes(),
        ValueRef::Null | ValueRef::Real(_) => Vec::new(),
    }
}

/// Second source of rowids: what the indexes say about the rows of a table.
#[derive(Debug, Default)]
pub(super) struct KeyIndex {
    /// Rowid of each key.
    pub(super) rowids: BTreeMap<Vec<u8>, i64>,
    /// Whether the index was read without an error, in the right order.
    pub(super) undamaged: bool,
}

/// An index that covers all rows of its table.
struct FullIndex {
    name: String,
    first_column: String,
    is_key: bool,
}

/// Lists the indexes of `table`. Damaged schema entries are missing here.
fn full_indexes(source: &Connection, table: &str, key: &str) -> StoreResult<Vec<FullIndex>> {
    let indexes = readable(
        source
            .prepare(
                "SELECT list.name, info.name,
                        list.\"unique\"
                        AND (SELECT COUNT(*) FROM pragma_index_info(list.name)) = 1
                 FROM pragma_index_list(?1) AS list, pragma_index_info(list.name) AS info
                 WHERE NOT list.partial AND info.seqno = 0 AND info.name IS NOT NULL",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([table], |row| {
                        let first_column: String = row.get(1)?;
                        Ok(FullIndex {
                            name: row.get(0)?,
                            is_key: row.get::<_, bool>(2)? && first_column == key,
                            first_column,
                        })
                    })?
                    .collect()
            }),
    )?;
    Ok(indexes.unwrap_or_default())
}

/// Reads the unique index on the column `key`, from both ends if it is damaged.
pub(super) fn read_key_index(source: &Connection, table: &str, key: &str) -> StoreResult<KeyIndex> {
    let mut index = KeyIndex::default();
    let Some(FullIndex { name, .. }) = full_indexes(source, table, key)?
        .into_iter()
        .find(|index| index.is_key)
    else {
        return Ok(index);
    };
    let mut repeats_left = REPEATS_LIMIT;
    for order in ["ASC", "DESC"] {
        let mut previous: Option<Vec<u8>> = None;
        let mut in_order = true;
        let complete = read_entries(
            source,
            &format!(
                "SELECT {key}, rowid FROM {table} INDEXED BY \"{name}\" ORDER BY {key} {order}"
            ),
            |row| {
                let key = key_bytes(row.get_ref(0)?);
                in_order &= previous.as_ref().is_none_or(|previous| key > *previous);
                let is_new = !index.rowids.contains_key(&key);
                index.rowids.entry(key.clone()).or_insert(row.get(1)?);
                previous = Some(key);
                Ok(is_new || take_one(&mut repeats_left))
            },
        )?;
        index.undamaged = complete && in_order;
        // The second pass is only for what the first one did not reach.
        if complete {
            break;
        }
    }
    Ok(index)
}

/// Rowids of `table` according to its other indexes and to the search table.
#[derive(Debug, Default)]
pub(super) struct OtherRowids {
    pub(super) rowids: BTreeSet<i64>,
    /// Size of the largest index that was read without an error.
    pub(super) undamaged_len: Option<usize>,
}

pub(super) fn read_other_rowids(
    source: &Connection,
    table: &str,
    key: &str,
) -> StoreResult<OtherRowids> {
    // `ORDER BY` the first column alone makes SQLite walk the index in one
    // direction or the other.
    let mut sources: Vec<(String, bool)> = full_indexes(source, table, key)?
        .into_iter()
        .filter(|index| !index.is_key)
        .map(|index| {
            let FullIndex {
                name, first_column, ..
            } = index;
            let sql = format!(
                "SELECT rowid FROM {table} INDEXED BY \"{name}\" ORDER BY \"{first_column}\""
            );
            (sql, true)
        })
        .collect();
    if table == "messages" {
        // One small row per message, except for unfinished ones.
        let sql = "SELECT id FROM messages_fts_docsize ORDER BY id";
        sources.push((sql.to_owned(), false));
    }

    let mut found = OtherRowids::default();
    for (sql, covers_all_rows) in sources {
        let mut rowids = BTreeSet::new();
        let mut repeats = 0;
        let mut repeats_left = REPEATS_LIMIT;
        for order in ["ASC", "DESC"] {
            let complete = read_entries(source, &format!("{sql} {order}"), |row| {
                if rowids.insert(row.get(0)?) {
                    return Ok(true);
                }
                repeats += 1;
                Ok(take_one(&mut repeats_left))
            })?;
            if complete {
                if covers_all_rows && repeats == 0 {
                    found.undamaged_len = found.undamaged_len.max(Some(rowids.len()));
                }
                break;
            }
        }
        found.rowids.append(&mut rowids);
    }
    Ok(found)
}

fn take_one(left: &mut u32) -> bool {
    *left = left.saturating_sub(1);
    *left > 0
}

/// Calls `on_entry` until it returns `false`. Returns whether the end was reached.
fn read_entries(
    source: &Connection,
    sql: &str,
    mut on_entry: impl FnMut(&Row<'_>) -> rusqlite::Result<bool>,
) -> StoreResult<bool> {
    let reached_end = readable(source.prepare(sql).and_then(|mut statement| {
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if !on_entry(row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }))?;
    Ok(reached_end.unwrap_or(false))
}
