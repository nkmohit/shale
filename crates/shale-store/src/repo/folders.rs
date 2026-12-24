//! Conversation folder CRUD.

use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::{Folder, FolderId, FolderSettings};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{expect_one, parse_id, parse_opt_id};

const FOLDER_COLUMNS: &str = "id, name, sort_order, instructions, default_preset_id";

type RawFolderRow = (String, String, i32, Option<String>, Option<String>);

fn read_folder_row(r: &Row<'_>) -> rusqlite::Result<RawFolderRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn build_folder(row: RawFolderRow) -> StoreResult<Folder> {
    let (id, name, sort_order, instructions, default_preset_id) = row;
    Ok(Folder {
        id: parse_id("folder id", &id)?,
        name,
        sort_order,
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

/// Folders.
impl Store {
    /// Inserts a folder.
    pub fn create_folder(&self, folder: &Folder) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO folders (id, name, sort_order, instructions, default_preset_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    folder.id.to_string(),
                    folder.name,
                    folder.sort_order,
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

    /// Deletes a folder; its conversations become unfiled and keep their copy of its
    /// setup. Returns `false` if absent.
    pub fn delete_folder(&self, id: FolderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM folders WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}
