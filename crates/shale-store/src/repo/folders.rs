//! Conversation folder CRUD.

use rusqlite::params;
use shale_core::{Folder, FolderId};

use crate::db::Store;
use crate::error::StoreResult;

use super::{expect_one, parse_id};

/// Folders.
impl Store {
    /// Inserts a folder.
    pub fn create_folder(&self, folder: &Folder) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)",
                params![folder.id.to_string(), folder.name, folder.sort_order],
            )?;
            Ok(())
        })
    }

    /// Lists folders by `sort_order`, then name.
    pub fn list_folders(&self) -> StoreResult<Vec<Folder>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, sort_order FROM folders ORDER BY sort_order, name, id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i32>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|(id, name, sort_order)| {
                    Ok(Folder {
                        id: parse_id("folder id", &id)?,
                        name,
                        sort_order,
                    })
                })
                .collect()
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

    /// Deletes a folder; its conversations become unfiled. Returns `false` if absent.
    pub fn delete_folder(&self, id: FolderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM folders WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}
