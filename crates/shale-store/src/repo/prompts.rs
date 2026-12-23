//! Reusable `/` slash-command prompt template CRUD.

use chrono::Utc;
use rusqlite::{Connection, Row, params};
use shale_core::{PromptCategory, PromptTemplate};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::parse_json;

pub(crate) fn upsert_prompt_template_tx(
    conn: &Connection,
    template: &PromptTemplate,
) -> StoreResult<()> {
    let slug = template.slug().trim().to_ascii_lowercase();
    let id = if template.id.trim().is_empty() {
        format!("custom:{slug}")
    } else {
        template.id.clone()
    };
    let tags_json = serde_json::to_string(&template.tags)?;
    let updated_at = if template.updated_at > 0 {
        template.updated_at
    } else {
        Utc::now().timestamp_millis()
    };
    let use_count = i64::try_from(template.use_count).unwrap_or(i64::MAX);
    conn.execute(
        "INSERT INTO prompt_templates
            (id, slug, title, description, category, body, tags_json, is_global, is_builtin, use_count, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
            slug = excluded.slug,
            title = excluded.title,
            description = excluded.description,
            category = excluded.category,
            body = excluded.body,
            tags_json = excluded.tags_json,
            is_global = excluded.is_global,
            is_builtin = excluded.is_builtin,
            use_count = excluded.use_count,
            updated_at = excluded.updated_at",
        params![
            id,
            slug,
            template.title,
            template.description,
            template.category.to_string(),
            template.body,
            tags_json,
            i64::from(template.is_global),
            i64::from(template.is_builtin),
            use_count,
            updated_at,
        ],
    )?;
    Ok(())
}

fn decode_prompt_template_row(row: &Row<'_>) -> StoreResult<PromptTemplate> {
    let id: String = row.get(0)?;
    let slug: String = row.get(1)?;
    let title: String = row.get(2)?;
    let description: String = row.get(3)?;
    let category_raw: String = row.get(4)?;
    let body: String = row.get(5)?;
    let tags_json: String = row.get(6)?;
    let is_global: i64 = row.get(7)?;
    let is_builtin: i64 = row.get(8)?;
    let use_count_raw: i64 = row.get(9)?;
    let updated_at: i64 = row.get(10)?;

    let tags: Vec<String> = parse_json("prompt_template.tags", &tags_json)?;
    Ok(PromptTemplate {
        id,
        command: format!("/{slug}"),
        title,
        description,
        category: PromptCategory::from_str_lossy(&category_raw),
        body,
        tags,
        is_global: is_global != 0,
        is_builtin: is_builtin != 0,
        use_count: u64::try_from(use_count_raw).unwrap_or(0),
        updated_at,
    })
}

/// Loads a prompt template by its stable `id`.
pub(crate) fn prompt_template_by_id(
    conn: &Connection,
    id: &str,
) -> StoreResult<Option<PromptTemplate>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, slug, title, description, category, body, tags_json,
                is_global, is_builtin, use_count, updated_at
         FROM prompt_templates
         WHERE id = ?1",
    )?;
    let mut rows = stmt.query(params![id])?;
    rows.next()?.map(decode_prompt_template_row).transpose()
}

/// Reusable `/` slash-command prompt templates.
impl Store {
    /// Lists all persisted prompt templates ordered by `use_count DESC, slug ASC`.
    pub fn list_prompt_templates(&self) -> StoreResult<Vec<PromptTemplate>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, slug, title, description, category, body, tags_json,
                        is_global, is_builtin, use_count, updated_at
                 FROM prompt_templates
                 ORDER BY use_count DESC, slug ASC",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(decode_prompt_template_row(row)?);
            }
            Ok(out)
        })
    }

    /// Loads a single prompt template by command (e.g. `"/review"`) or slug (`"review"`).
    pub fn get_prompt_template(&self, command_or_slug: &str) -> StoreResult<PromptTemplate> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, slug, title, description, category, body, tags_json,
                        is_global, is_builtin, use_count, updated_at
                 FROM prompt_templates
                 WHERE slug = ?1",
            )?;
            let mut rows = stmt.query(params![slug])?;
            match rows.next()? {
                Some(row) => decode_prompt_template_row(row),
                None => Err(StoreError::not_found("prompt_template", command_or_slug)),
            }
        })
    }

    /// Inserts or updates a prompt template by `id`.
    ///
    /// Returns a SQLite constraint error if a different `id` attempts to claim an
    /// already-existing `slug`.
    pub fn upsert_prompt_template(&self, template: &PromptTemplate) -> StoreResult<()> {
        template
            .validate()
            .map_err(|err| StoreError::corrupt("prompt_template", err.to_string()))?;
        self.with_tx(|tx| upsert_prompt_template_tx(tx, template))
    }

    /// Deletes a prompt template by command (e.g. `"/review"`) or slug (`"review"`).
    /// Returns `false` if absent.
    pub fn delete_prompt_template(&self, command_or_slug: &str) -> StoreResult<bool> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM prompt_templates WHERE slug = ?1 OR id = ?2",
                params![slug, command_or_slug.trim()],
            )? > 0)
        })
    }

    /// Increments `use_count` for a prompt template by command or slug.
    pub fn record_prompt_template_use(&self, command_or_slug: &str) -> StoreResult<bool> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        let now = Utc::now().timestamp_millis();
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE prompt_templates
                 SET use_count = use_count + 1, updated_at = ?2
                 WHERE slug = ?1",
                params![slug, now],
            )? > 0)
        })
    }

    /// Replaces the full persisted prompt template library atomically (used by JSON import).
    pub fn replace_all_prompt_templates(&self, templates: &[PromptTemplate]) -> StoreResult<()> {
        for tpl in templates {
            tpl.validate()
                .map_err(|err| StoreError::corrupt("prompt_template", err.to_string()))?;
        }
        self.with_tx(|tx| {
            tx.execute("DELETE FROM prompt_templates", [])?;
            for tpl in templates {
                upsert_prompt_template_tx(tx, tpl)?;
            }
            Ok(())
        })
    }
}
