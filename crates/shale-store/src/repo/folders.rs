//! Conversation folder CRUD, reordering, and nesting validation.

use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{Folder, FolderId, FolderSettings, MAX_FOLDER_DEPTH};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{expect_one, parse_id, parse_opt_id};

const FOLDER_COLUMNS: &str = "id, name, sort_order, parent_id, instructions, default_preset_id";

type RawFolderRow = (
    String,
    String,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn read_folder_row(r: &Row<'_>) -> rusqlite::Result<RawFolderRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn build_folder(row: RawFolderRow) -> StoreResult<Folder> {
    let (id, name, sort_order, parent_id, instructions, default_preset_id) = row;
    Ok(Folder {
        id: parse_id("folder id", &id)?,
        name,
        sort_order,
        parent_id: parse_opt_id("folder parent", parent_id)?,
        instructions,
        default_preset_id: parse_opt_id("folder preset", default_preset_id)?,
    })
}

pub(super) fn load_folder(conn: &Connection, id: FolderId) -> StoreResult<Folder> {
    let sql = format!("SELECT {FOLDER_COLUMNS} FROM folders WHERE id = ?1");
    let row = conn
        .query_row(&sql, params![id.to_string()], read_folder_row)
        .optional()?
        .ok_or_else(|| StoreError::not_found("folder", id))?;
    build_folder(row)
}

/// Verifies that placing `folder_id` (or a new folder when `None`) under `parent_id`
/// references an existing parent, introduces no ancestor cycle, and stays within
/// [`MAX_FOLDER_DEPTH`].
pub(crate) fn validate_folder_parent_tx(
    conn: &Connection,
    folder_id: Option<FolderId>,
    parent_id: Option<FolderId>,
) -> StoreResult<()> {
    let Some(parent_id) = parent_id else {
        return Ok(());
    };
    if folder_id == Some(parent_id) {
        return Err(StoreError::InvalidInput(
            "A folder cannot be moved inside itself.".to_owned(),
        ));
    }
    let parent_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM folders WHERE id = ?1)",
        params![parent_id.to_string()],
        |r| r.get(0),
    )?;
    if !parent_exists {
        return Err(StoreError::not_found("folder", parent_id));
    }

    let max_walk = i64::try_from(MAX_FOLDER_DEPTH.saturating_add(64)).unwrap_or(68);
    let parent_depth: usize = if let Some(moving_id) = folder_id {
        let (cycle, depth): (bool, i64) = conn.query_row(
            "WITH RECURSIVE ancestors(id, parent_id, depth) AS (
                 SELECT id, parent_id, 1
                 FROM folders
                 WHERE id = ?1
                 UNION
                 SELECT f.id, f.parent_id, a.depth + 1
                 FROM folders f
                 JOIN ancestors a ON f.id = a.parent_id
                 WHERE a.depth < ?3
             )
             SELECT EXISTS(SELECT 1 FROM ancestors WHERE id = ?2),
                    COALESCE(MAX(depth), 0)
             FROM ancestors",
            params![parent_id.to_string(), moving_id.to_string(), max_walk],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if cycle {
            return Err(StoreError::InvalidInput(
                "Cannot move a folder into one of its own subfolders.".to_owned(),
            ));
        }
        usize::try_from(depth).unwrap_or(MAX_FOLDER_DEPTH.saturating_add(1))
    } else {
        let depth: i64 = conn.query_row(
            "WITH RECURSIVE ancestors(id, parent_id, depth) AS (
                 SELECT id, parent_id, 1
                 FROM folders
                 WHERE id = ?1
                 UNION
                 SELECT f.id, f.parent_id, a.depth + 1
                 FROM folders f
                 JOIN ancestors a ON f.id = a.parent_id
                 WHERE a.depth < ?2
             )
             SELECT COALESCE(MAX(depth), 0) FROM ancestors",
            params![parent_id.to_string(), max_walk],
            |r| r.get(0),
        )?;
        usize::try_from(depth).unwrap_or(MAX_FOLDER_DEPTH.saturating_add(1))
    };

    let subtree_height: usize = if let Some(moving_id) = folder_id {
        let height: i64 = conn.query_row(
            "WITH RECURSIVE descendants(id, depth) AS (
                 SELECT id, 1
                 FROM folders
                 WHERE id = ?1
                 UNION
                 SELECT f.id, d.depth + 1
                 FROM folders f
                 JOIN descendants d ON f.parent_id = d.id
                 WHERE d.depth < ?2
             )
             SELECT COALESCE(MAX(depth), 1) FROM descendants",
            params![moving_id.to_string(), max_walk],
            |r| r.get(0),
        )?;
        usize::try_from(height).unwrap_or(MAX_FOLDER_DEPTH.saturating_add(1))
    } else {
        1
    };

    if parent_depth.saturating_add(subtree_height) > MAX_FOLDER_DEPTH {
        return Err(StoreError::InvalidInput(format!(
            "Folders can only be nested up to {MAX_FOLDER_DEPTH} levels deep."
        )));
    }
    Ok(())
}

/// Folders.
impl Store {
    /// Inserts a folder, validating `folder.parent_id` if present.
    pub fn create_folder(&self, folder: &Folder) -> StoreResult<()> {
        self.with_tx(|tx| {
            validate_folder_parent_tx(tx, None, folder.parent_id)?;
            tx.execute(
                "INSERT INTO folders (id, name, sort_order, parent_id, instructions, default_preset_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    folder.id.to_string(),
                    folder.name,
                    folder.sort_order,
                    folder.parent_id.map(|p| p.to_string()),
                    folder.instructions,
                    folder.default_preset_id.map(|p| p.to_string()),
                ],
            )?;
            Ok(())
        })
    }

    /// Lists folders by `sort_order`, then name.
    pub fn list_folders(&self) -> StoreResult<Vec<Folder>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {FOLDER_COLUMNS} FROM folders ORDER BY sort_order, name, id"
            ))?;
            let rows = stmt
                .query_map([], read_folder_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(build_folder).collect()
        })
    }

    /// Saves the instructions and default preset of a folder, unless they no longer are
    /// what the caller `loaded`. In that case nothing changes, and the current ones are
    /// returned. The copies held by existing conversations do not change.
    pub fn set_folder_setup(
        &self,
        id: FolderId,
        loaded: &FolderSettings,
        settings: &FolderSettings,
    ) -> StoreResult<Option<FolderSettings>> {
        let settings =
            FolderSettings::new(settings.instructions.as_deref(), settings.default_preset_id);
        self.with_tx(|tx| {
            let current = FolderSettings::of(&load_folder(tx, id)?);
            if current == settings {
                return Ok(None);
            }
            if current != *loaded {
                return Ok(Some(current));
            }
            let n = tx.execute(
                "UPDATE folders SET instructions = ?2, default_preset_id = ?3 WHERE id = ?1",
                params![
                    id.to_string(),
                    settings.instructions,
                    settings.default_preset_id.map(|p| p.to_string()),
                ],
            )?;
            expect_one(n, "folder", id)?;
            Ok(None)
        })
    }

    /// Renames a folder.
    pub fn rename_folder(&self, id: FolderId, name: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE folders SET name = ?2 WHERE id = ?1",
                params![id.to_string(), name],
            )?;
            expect_one(n, "folder", id)
        })
    }

    /// Changes a folder's sidebar position.
    pub fn set_folder_order(&self, id: FolderId, sort_order: i32) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE folders SET sort_order = ?2 WHERE id = ?1",
                params![id.to_string(), sort_order],
            )?;
            expect_one(n, "folder", id)
        })
    }

    /// Updates `sort_order` for every listed folder (`0, 1, 2, ...`) in one atomic transaction.
    pub fn reorder_folders(&self, ordered_ids: &[FolderId]) -> StoreResult<()> {
        let mut seen = std::collections::HashSet::with_capacity(ordered_ids.len());
        for id in ordered_ids {
            if !seen.insert(*id) {
                return Err(StoreError::InvalidInput(
                    "Duplicate folder in reorder list.".to_owned(),
                ));
            }
        }
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached("UPDATE folders SET sort_order = ?2 WHERE id = ?1")?;
            for (idx, id) in ordered_ids.iter().enumerate() {
                let order = i32::try_from(idx).unwrap_or(i32::MAX);
                let n = stmt.execute(params![id.to_string(), order])?;
                expect_one(n, "folder", *id)?;
            }
            Ok(())
        })
    }

    /// Moves a folder under `parent_id` (`None` = top-level) after rejecting missing parents,
    /// ancestor cycles, and nesting beyond [`MAX_FOLDER_DEPTH`].
    pub fn move_folder(&self, id: FolderId, parent_id: Option<FolderId>) -> StoreResult<()> {
        self.with_tx(|tx| {
            let _ = load_folder(tx, id)?;
            validate_folder_parent_tx(tx, Some(id), parent_id)?;
            let n = tx.execute(
                "UPDATE folders SET parent_id = ?2 WHERE id = ?1",
                params![id.to_string(), parent_id.map(|p| p.to_string())],
            )?;
            expect_one(n, "folder", id)
        })
    }

    /// Deletes a folder; its conversations become unfiled and keep their copy of its
    /// setup, and any child folders become top-level via `ON DELETE SET NULL`.
    /// Returns `false` if absent.
    pub fn delete_folder(&self, id: FolderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM folders WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}

/// Orders `(id, parent_id)` pairs so every parent precedes its children while preserving input
/// order among ready siblings. Missing parents are treated as roots; cyclic leftovers are appended
/// in original order so no entry is ever dropped.
pub(crate) fn topo_sort_folder_ids(entries: &[(String, Option<String>)]) -> Vec<String> {
    use std::collections::{HashMap, HashSet};
    let present: HashSet<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut emitted = vec![false; entries.len()];
    let mut queue = std::collections::VecDeque::new();
    for (idx, (_, parent)) in entries.iter().enumerate() {
        match parent.as_deref() {
            Some(pid) if present.contains(pid) => {
                children.entry(pid).or_default().push(idx);
            }
            _ => queue.push_back(idx),
        }
    }
    let mut ordered = Vec::with_capacity(entries.len());
    while let Some(idx) = queue.pop_front() {
        if emitted[idx] {
            continue;
        }
        emitted[idx] = true;
        let id = &entries[idx].0;
        ordered.push(id.clone());
        if let Some(kids) = children.remove(id.as_str()) {
            for kid in kids {
                queue.push_back(kid);
            }
        }
    }
    for (idx, (id, _)) in entries.iter().enumerate() {
        if !emitted[idx] {
            ordered.push(id.clone());
        }
    }
    ordered
}

/// Orders `folders` so every parent precedes its children while preserving input order among
/// ready siblings. Missing parents are treated as roots; cyclic leftovers stay in original order.
pub(crate) fn topo_sort_folders(folders: Vec<Folder>) -> Vec<Folder> {
    use std::collections::{HashMap, HashSet};
    let present: HashSet<FolderId> = folders.iter().map(|f| f.id).collect();
    let mut children: HashMap<FolderId, Vec<usize>> = HashMap::new();
    let mut emitted = vec![false; folders.len()];
    let mut queue = std::collections::VecDeque::new();
    for (idx, folder) in folders.iter().enumerate() {
        match folder.parent_id {
            Some(pid) if present.contains(&pid) => {
                children.entry(pid).or_default().push(idx);
            }
            _ => queue.push_back(idx),
        }
    }
    let mut slots: Vec<Option<Folder>> = folders.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(slots.len());
    while let Some(idx) = queue.pop_front() {
        if emitted[idx] {
            continue;
        }
        emitted[idx] = true;
        if let Some(folder) = slots[idx].take() {
            let id = folder.id;
            ordered.push(folder);
            if let Some(kids) = children.remove(&id) {
                for kid in kids {
                    queue.push_back(kid);
                }
            }
        }
    }
    for folder in slots.into_iter().flatten() {
        ordered.push(folder);
    }
    ordered
}
