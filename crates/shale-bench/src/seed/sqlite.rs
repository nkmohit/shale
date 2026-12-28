//! Fills a database and searches it.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::DateTime;
use rusqlite::{Connection, params};
use shale_core::{ConversationId, FolderId, MessageId, Role, SearchHit};
use shale_store::{MemorySecretStore, Store};

use super::SeedConfig;
use super::corpus::{for_each_seeded_conversation, generate_folders};

// ============================================================================
// Exporters: SQLite WAL + FTS5, Portable Shale JSON, and ChatGPT Export JSON
// ============================================================================

/// Opens a [`shale_store::Store`] backed by `path` using an in-memory secret store
/// so migrations, WAL pragmas, and built-in defaults match the Shale desktop application.
pub fn open_shale_store(path: &Path) -> Result<Store> {
    Store::open(path, Arc::new(MemorySecretStore::new()))
        .with_context(|| format!("failed to open shale-store database at {}", path.display()))
}

/// Opens a SQLite database at `path` and configures Shale's required WAL & safety pragmas.
pub fn open_configured_sqlite(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("failed to open SQLite database at {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -8000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 0;",
    )
    .context("failed to apply SQLite WAL and safety pragmas")?;
    Ok(conn)
}

/// Applies all versioned `shale-store` SQLite migrations (V1 core tables + 3-column FTS5,
/// V2 local knowledge base tables) onto `conn`.
pub fn init_sqlite_schema(conn: &mut Connection) -> Result<()> {
    shale_store::migrations::run(conn)
        .context("failed to apply shale-store SQLite + FTS5 migrations")
}

/// Streams a deterministic dataset directly into a real [`shale_store::Store`] SQLite WAL + FTS5
/// database so `shale --db <path>` opens it seamlessly without schema drift.
///
/// Returns `(conversation_count, message_count)`.
pub fn seed_sqlite_database(config: SeedConfig, db_path: &Path) -> Result<(usize, usize)> {
    let store = open_shale_store(db_path)?;

    let existing_folders: HashSet<FolderId> = store
        .list_folders()
        .context("failed to list existing folders before seeding")?
        .into_iter()
        .map(|f| f.id)
        .collect();
    for folder in &generate_folders(config.seed) {
        if !existing_folders.contains(&folder.id) {
            store
                .create_folder(folder)
                .with_context(|| format!("failed to insert seeded folder '{}'", folder.name))?;
        }
    }

    let mut total_convs = 0usize;
    let mut total_msgs = 0usize;

    for_each_seeded_conversation(config, |seeded| {
        let msg_count = seeded.messages.len();
        let tree = seeded
            .into_tree()
            .context("seeded conversation failed ConversationTree validation")?;
        store
            .save_tree(&tree)
            .context("failed to persist seeded conversation tree via shale-store")?;
        total_convs += 1;
        total_msgs += msg_count;
        Ok(())
    })?;

    store
        .optimize_fts()
        .context("failed to optimize messages_fts index after bulk seed")?;

    Ok((total_convs, total_msgs))
}

/// Sanitizes arbitrary user search input into a safe FTS5 `MATCH` expression that
/// never triggers `fts5: syntax error` on quotes, hyphens, colons, or unbalanced operators.
#[must_use]
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Preserve explicit balanced double-quoted phrase queries when clean.
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && trimmed.len() > 2
        && !trimmed[1..trimmed.len() - 1].contains('"')
    {
        let inner: String = trimmed[1..trimmed.len() - 1]
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch.is_whitespace() || ch == '_' {
                    ch
                } else {
                    ' '
                }
            })
            .collect();
        let normalized: Vec<&str> = inner.split_whitespace().collect();
        if !normalized.is_empty() {
            return Some(format!("\"{}\"", normalized.join(" ")));
        }
    }

    let mut clauses = Vec::new();
    for raw_tok in trimmed.split_whitespace() {
        let has_prefix_star = raw_tok.ends_with('*') && raw_tok.len() > 1;
        let cleaned: String = raw_tok
            .chars()
            .filter(|ch| ch.is_alphanumeric() || *ch == '_')
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let upper = cleaned.to_ascii_uppercase();
        if matches!(upper.as_str(), "AND" | "OR" | "NOT" | "NEAR") {
            clauses.push(format!("\"{cleaned}\""));
        } else if has_prefix_star {
            clauses.push(format!("{cleaned}*"));
        } else {
            clauses.push(format!("\"{cleaned}\""));
        }
    }

    (!clauses.is_empty()).then(|| clauses.join(" "))
}

/// Executes a ranked FTS5 top-N query (`ORDER BY rank LIMIT ?2`) directly against the
/// `shale-store` schema (`messages.seq`, `i64` microsecond `created_at`) and maps rows into
/// [`SearchHit`].
pub fn execute_fts5_search(
    conn: &Connection,
    raw_query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let Some(fts_expr) = sanitize_fts5_query(raw_query) else {
        return Ok(Vec::new());
    };
    let highlight_terms: Vec<String> = raw_query
        .split_whitespace()
        .flat_map(|raw| {
            let trimmed = raw.trim_matches('"').trim_end_matches('*');
            trimmed
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|p| !p.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        })
        .collect();

    let mut stmt = conn.prepare_cached(
        "WITH top_hits AS MATERIALIZED (
             SELECT rowid AS fts_rowid, rank AS fts_rank
             FROM messages_fts
             WHERE messages_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2
         )
         SELECT
            m.conversation_id,
            c.title,
            m.id,
            m.content,
            m.role,
            m.created_at
         FROM top_hits t
         JOIN messages m ON m.seq = t.fts_rowid
         JOIN conversations c ON c.id = m.conversation_id
         ORDER BY t.fts_rank ASC",
    )?;

    let mut rows = stmt.query(params![fts_expr, limit as i64])?;
    let mut hits = Vec::new();

    while let Some(row) = rows.next()? {
        let conv_id_s: String = row.get(0)?;
        let conv_title: String = row.get(1)?;
        let msg_id_s: String = row.get(2)?;
        let content: String = row.get(3)?;
        let role_s: String = row.get(4)?;
        let created_us: i64 = row.get(5)?;

        let snippet = format_excerpt(&content, &highlight_terms, 16);
        let conversation_id = ConversationId::parse_str(&conv_id_s)
            .with_context(|| format!("invalid conversation UUID in FTS5 hit: {conv_id_s}"))?;
        let message_id = MessageId::parse_str(&msg_id_s)
            .with_context(|| format!("invalid message UUID in FTS5 hit: {msg_id_s}"))?;
        let role = match role_s.as_str() {
            "system" => Role::System,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            _ => Role::User,
        };
        let created_at = DateTime::from_timestamp_micros(created_us).unwrap_or_default();

        hits.push(SearchHit {
            conversation_id,
            conversation_title: conv_title,
            message_id: Some(message_id),
            snippet,
            role,
            created_at,
            has_code: content.contains('`'),
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        });
    }

    Ok(hits)
}

fn format_excerpt(content: &str, terms: &[String], max_tokens: usize) -> String {
    let words: Vec<&str> = content.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let window = max_tokens.max(1);
    let matches_term = |w: &str| {
        let cleaned: String = w
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .flat_map(char::to_lowercase)
            .collect();
        !cleaned.is_empty()
            && terms.iter().any(|t| {
                cleaned == *t
                    || cleaned.starts_with(t.as_str())
                    || (t.len() >= 4 && cleaned.len() >= 4 && t.starts_with(&cleaned))
            })
    };

    let first_match = words.iter().position(|w| matches_term(w)).unwrap_or(0);
    let start = first_match.saturating_sub(window / 3);
    let end = (start + window).min(words.len());
    let start = end.saturating_sub(window);

    let mut out = String::with_capacity(window * 10);
    if start > 0 {
        out.push('…');
    }
    for (idx, word) in words[start..end].iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if matches_term(word) {
            out.push('[');
            out.push_str(word);
            out.push(']');
        } else {
            out.push_str(word);
        }
    }
    if end < words.len() {
        out.push('…');
    }
    out
}
