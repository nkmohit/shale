//! Full-text search over message content using SQLite FTS5.
//!
//! User input is never passed to FTS5 verbatim. [`sanitize_fts_query`] turns it
//! into a conjunction of quoted phrases so operators and punctuation (`"`, `*`,
//! `-`, `:`, `OR`, `NEAR(`, parentheses, …) can never raise an FTS5 syntax error.

use std::borrow::Cow;
use std::ops::Range;
use std::time::Instant;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use shale_core::{
    Role, SearchArchivedScope, SearchHit, SearchHitSource, SearchOptions, SearchPage, SearchSort,
    normalize_tag,
};
pub use shale_core::{SNIPPET_CLOSE, SNIPPET_OPEN};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::fts_text::{
    REINDEX_BEFORE_SETTING_KEY, extract_attachments_fts_text_conn, extract_tool_calls_fts_text,
    is_unspaced_script, separate_unspaced_scripts,
};
use crate::repo::{
    enum_from_string, enum_to_string, from_micros, get_setting_tx, parse_json, parse_opt_id,
    set_setting_tx,
};
use crate::search_matches::MatchFinder;

/// Maximum number of terms honoured in a single query.
const MAX_TERMS: usize = 16;
/// Maximum number of unspaced-script characters honoured in a single query. Each
/// one is its own index token and costs a posting list scan, so a pasted
/// paragraph would otherwise take seconds.
const MAX_UNSPACED_CHARS: usize = 64;
/// Maximum number of rows one [`Store::reindex_unspaced_text_batch`] call visits.
const REINDEX_BATCH_ROWS: usize = 500;
/// Number of characters after which such a batch ends early, so that a batch of
/// long messages does not hold the write lock for long either.
const REINDEX_BATCH_CHARS: i64 = 100_000;
/// Maximum number of snippet tokens.
const SNIPPET_TOKENS: usize = 18;
/// Maximum number of Unicode scalar values in [`SearchHit::snippet`],
/// including ellipses and highlight markers.
pub const SNIPPET_MAX_CHARS: usize = 240;
/// Maximum number of title hits reserved ahead of message hits when both overflow `limit`.
const MAX_TITLE_HITS: usize = 10;
/// Chunk size for batched `WHERE seq IN (...)` lookups (safely below SQLite's historical 999 limit).
const SQL_IN_CHUNK_SIZE: usize = 900;
/// Maximum number of archived message rowids loaded into memory for the unfiltered
/// relevance fast path before falling back to the SQL-filtered query path.
const MAX_FAST_PATH_EXCLUDED_ARCHIVED_ROWS: usize = 4096;

const SQL_SEARCH_TITLES_RELEVANCE: &str = "WITH top_titles AS MATERIALIZED (
     SELECT rowid AS conv_rowid, rank AS conv_rank
     FROM conversations_fts
     WHERE conversations_fts MATCH ?1
     ORDER BY rank ASC, rowid DESC
     LIMIT ?2 OFFSET ?3
 )
 SELECT c.id, c.title, c.updated_at, c.archived, c.folder_id, c.tags_json
 FROM top_titles t
 JOIN conversations_fts_keys k ON k.fts_rowid = t.conv_rowid
 JOIN conversations c ON c.id = k.conversation_id
 ORDER BY t.conv_rank ASC, t.conv_rowid DESC";

const SQL_SEARCH_TITLES_NEWEST: &str =
    "SELECT k.conversation_id, c.title, c.updated_at, c.archived, c.folder_id, c.tags_json
 FROM (
     SELECT rowid AS conv_rowid
     FROM conversations_fts
     WHERE conversations_fts MATCH ?1
 ) t
 JOIN conversations_fts_keys k ON k.fts_rowid = t.conv_rowid
 JOIN conversations c ON c.id = k.conversation_id
 ORDER BY c.updated_at DESC, t.conv_rowid DESC
 LIMIT ?2 OFFSET ?3";

const SQL_SEARCH_UNFILTERED_FTS_STREAM: &str =
    "SELECT rowid, rank FROM messages_fts WHERE messages_fts MATCH ?1";

const SQL_COUNT_UNFILTERED_MESSAGES: &str =
    "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH ?1";

const SQL_COUNT_UNFILTERED_GROUPED_MESSAGES: &str = "SELECT COUNT(DISTINCT m.conversation_id)
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid
     WHERE messages_fts MATCH ?1";

/// Resolved conversation-level SQL predicates shared across title, message, and count queries.
#[derive(Clone, Copy)]
struct ConvSearchFilter<'a> {
    archived: SearchArchivedScope,
    tag: Option<&'a str>,
    folder_id: Option<&'a str>,
}

impl ConvSearchFilter<'_> {
    fn is_unfiltered(self) -> bool {
        self.archived == SearchArchivedScope::Include
            && self.tag.is_none()
            && self.folder_id.is_none()
    }
}

/// Recursive CTE resolving `folder_id` and all nested descendants via `folders.parent_id`.
///
/// Uses `UNION` (deduplicating on `id`) so even a corrupt cycle terminates cleanly without
/// visiting any folder twice.
fn folder_subtree_cte(folder_param: usize) -> String {
    format!(
        "folder_subtree(id) AS (
     SELECT id FROM folders WHERE id = ?{folder_param}
     UNION
     SELECT f.id
     FROM folders f
     JOIN folder_subtree ON f.parent_id = folder_subtree.id
 )"
    )
}

fn append_conv_filters(
    filters: &mut String,
    archived: SearchArchivedScope,
    tag_param: Option<usize>,
    has_folder: bool,
) {
    match archived {
        SearchArchivedScope::Include => {}
        SearchArchivedScope::Exclude => filters.push_str("\n       AND c.archived = 0"),
        SearchArchivedScope::Only => filters.push_str("\n       AND c.archived = 1"),
    }
    if let Some(p) = tag_param {
        filters.push_str(&format!(
            "\n       AND EXISTS (SELECT 1 FROM conversation_tags ct WHERE ct.conversation_id = c.id AND ct.tag = ?{p})"
        ));
    }
    if has_folder {
        filters.push_str("\n       AND c.folder_id IN (SELECT id FROM folder_subtree)");
    }
}

fn build_title_search_sql(
    sort: SearchSort,
    archived: SearchArchivedScope,
    has_tag: bool,
    has_folder: bool,
) -> String {
    if archived == SearchArchivedScope::Include && !has_tag && !has_folder {
        return match sort {
            SearchSort::Relevance => SQL_SEARCH_TITLES_RELEVANCE.to_owned(),
            SearchSort::Newest => SQL_SEARCH_TITLES_NEWEST.to_owned(),
        };
    }
    let mut next_param = 4usize;
    let tag_param = has_tag.then(|| {
        let p = next_param;
        next_param += 1;
        p
    });
    let folder_cte = if has_folder {
        format!("WITH RECURSIVE {}\n", folder_subtree_cte(next_param))
    } else {
        String::new()
    };
    let mut filters = String::new();
    append_conv_filters(&mut filters, archived, tag_param, has_folder);
    let order = match sort {
        SearchSort::Relevance => "conversations_fts.rank ASC, conversations_fts.rowid DESC",
        SearchSort::Newest => "c.updated_at DESC, conversations_fts.rowid DESC",
    };
    format!(
        "{folder_cte}SELECT c.id, c.title, c.updated_at, c.archived, c.folder_id, c.tags_json
 FROM conversations_fts
 JOIN conversations_fts_keys k ON k.fts_rowid = conversations_fts.rowid
 JOIN conversations c ON c.id = k.conversation_id
 WHERE conversations_fts MATCH ?1{filters}
 ORDER BY {order}
 LIMIT ?2 OFFSET ?3"
    )
}

fn build_count_messages_sql(
    archived: SearchArchivedScope,
    has_tag: bool,
    has_folder: bool,
    group_by_conversation: bool,
) -> String {
    if archived == SearchArchivedScope::Include && !has_tag && !has_folder {
        return if group_by_conversation {
            SQL_COUNT_UNFILTERED_GROUPED_MESSAGES.to_owned()
        } else {
            SQL_COUNT_UNFILTERED_MESSAGES.to_owned()
        };
    }
    let mut next_param = 2usize;
    let tag_param = has_tag.then(|| {
        let p = next_param;
        next_param += 1;
        p
    });
    let folder_cte = if has_folder {
        format!("WITH RECURSIVE {}\n", folder_subtree_cte(next_param))
    } else {
        String::new()
    };
    let mut filters = String::new();
    append_conv_filters(&mut filters, archived, tag_param, has_folder);
    let count_expr = if group_by_conversation {
        "COUNT(DISTINCT m.conversation_id)"
    } else {
        "COUNT(*)"
    };
    format!(
        "{folder_cte}SELECT {count_expr}
 FROM messages_fts
 JOIN messages m ON m.seq = messages_fts.rowid
 JOIN conversations c ON c.id = m.conversation_id
 WHERE messages_fts MATCH ?1{filters}"
    )
}

#[allow(clippy::too_many_arguments)]
fn build_search_sql(
    has_role: bool,
    has_code: bool,
    has_conversation: bool,
    archived: SearchArchivedScope,
    has_tag: bool,
    has_folder: bool,
    sort: SearchSort,
    group_by_conversation: bool,
) -> String {
    let mut next_param = 4usize;
    let mut filters = String::new();
    if has_role {
        filters.push_str(&format!("\n       AND m.role = ?{next_param}"));
        next_param += 1;
    }
    if has_code {
        filters.push_str("\n       AND instr(m.content, '`') > 0");
    }
    if has_conversation {
        filters.push_str(&format!("\n       AND m.conversation_id = ?{next_param}"));
        next_param += 1;
    }
    let tag_param = has_tag.then(|| {
        let p = next_param;
        next_param += 1;
        p
    });
    let folder_cte_prefix = if has_folder {
        format!("WITH RECURSIVE {},\n ", folder_subtree_cte(next_param))
    } else {
        "WITH ".to_owned()
    };
    let needs_inner_conv = archived != SearchArchivedScope::Include || has_tag || has_folder;
    let inner_conv_join = if needs_inner_conv {
        "\n     JOIN conversations c ON c.id = m.conversation_id"
    } else {
        ""
    };
    append_conv_filters(&mut filters, archived, tag_param, has_folder);

    let (inner_order, top_order, outer_order) = match sort {
        SearchSort::Relevance => (
            "messages_fts.rank ASC, m.created_at DESC, messages_fts.rowid DESC",
            "fts_rank ASC, created_at DESC, fts_rowid DESC",
            "t.fts_rank ASC, m.created_at DESC, t.fts_rowid DESC",
        ),
        SearchSort::Newest => (
            "m.created_at DESC, messages_fts.rowid DESC",
            "created_at DESC, fts_rowid DESC",
            "m.created_at DESC, t.fts_rowid DESC",
        ),
    };
    let has_code_select = if has_code {
        "1"
    } else {
        "instr(m.content, '`') > 0"
    };

    if group_by_conversation {
        format!(
            "{folder_cte_prefix}ranked AS (
     SELECT messages_fts.rowid AS fts_rowid,
            messages_fts.rank AS fts_rank,
            m.created_at AS created_at,
            ROW_NUMBER() OVER (
                PARTITION BY m.conversation_id
                ORDER BY {inner_order}
            ) AS conv_rn,
            COUNT(*) OVER (
                PARTITION BY m.conversation_id
                ORDER BY {inner_order}
                ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING
            ) AS conv_hits
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid{inner_conv_join}
     WHERE messages_fts MATCH ?1{filters}
 ),
 top_hits AS MATERIALIZED (
     SELECT fts_rowid, fts_rank, created_at, conv_hits
     FROM ranked
     WHERE conv_rn = 1
     ORDER BY {top_order}
     LIMIT ?2 OFFSET ?3
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        {has_code_select},
        t.conv_hits,
        c.archived, c.folder_id, c.tags_json
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY {outer_order}"
        )
    } else {
        format!(
            "{folder_cte_prefix}top_hits AS MATERIALIZED (
     SELECT messages_fts.rowid AS fts_rowid,
            messages_fts.rank AS fts_rank,
            m.created_at AS created_at
     FROM messages_fts
     JOIN messages m ON m.seq = messages_fts.rowid{inner_conv_join}
     WHERE messages_fts MATCH ?1{filters}
     ORDER BY {inner_order}
     LIMIT ?2 OFFSET ?3
 )
 SELECT m.id, m.conversation_id, c.title,
        m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
        m.role, m.created_at,
        {has_code_select},
        1,
        c.archived, c.folder_id, c.tags_json
 FROM top_hits t
 JOIN messages m ON m.seq = t.fts_rowid
 JOIN conversations c ON c.id = m.conversation_id
 ORDER BY {outer_order}"
        )
    }
}

/// Converts free-form user text into a safe FTS5 `MATCH` expression.
///
/// * Whitespace-separated words become quoted phrases ANDed together, so
///   `a-b` matches the tokens `a` and `b` adjacent to each other.
/// * Text inside balanced double quotes is kept as one phrase.
/// * A trailing `*` on a word or quoted phrase requests prefix matching.
/// * Words without any alphanumeric character (`-`, `*`, `""`) are dropped.
/// * `OR`, `AND`, `NOT`, `NEAR` are treated as ordinary words.
///
/// Returns `None` when nothing searchable remains.
#[must_use]
pub fn sanitize_fts_query(input: &str) -> Option<String> {
    let (terms, _) = quoted_terms_checked(input);
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
pub(crate) fn quoted_terms(input: &str) -> Vec<String> {
    quoted_terms_checked(input).0
}

/// Returns the quoted phrases that [`sanitize_fts_query`] joins, plus whether
/// at least one additional searchable term beyond [`MAX_TERMS`] was dropped.
pub(crate) fn quoted_terms_checked(input: &str) -> (Vec<String>, bool) {
    let cleaned: String = input
        .chars()
        .map(|c| if c == '\0' || c.is_control() { ' ' } else { c })
        .collect();
    let mut terms: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut chars = cleaned.chars().peekable();

    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else { break };
        let (text, prefix) = if first == '"' {
            chars.next();
            let mut phrase = String::new();
            for c in chars.by_ref() {
                if c == '"' {
                    break;
                }
                phrase.push(c);
            }
            let prefix = chars.peek() == Some(&'*');
            if prefix {
                chars.next();
            }
            (phrase, prefix)
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '"' {
                    break;
                }
                word.push(c);
                chars.next();
            }
            let prefix = word.ends_with('*');
            (word.trim_end_matches('*').to_owned(), prefix)
        };
        if text.chars().any(char::is_alphanumeric) {
            if terms.len() == MAX_TERMS {
                truncated = true;
                break;
            }
            let escaped = text.replace('"', "\"\"");
            let mut term = format!("\"{escaped}\"");
            if prefix {
                term.push('*');
            }
            terms.push(term);
        }
    }

    (terms, truncated)
}

/// Result of one [`Store::reindex_unspaced_text_batch`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexBatch {
    /// Number of index rows this batch rewrote.
    pub updated: usize,
    /// `true` once no rows are left to visit.
    pub finished: bool,
}

impl Store {
    /// Searches message content without role or code filters, returning up to
    /// `limit` hits ranked by BM25 (best first, breaking ties by newest message)
    /// with highlighted snippets, plus the elapsed milliseconds.
    ///
    /// Equivalent to calling [`Self::search_messages_filtered`] with `role = None`
    /// and `has_code = false`.
    pub fn search_messages(&self, query: &str, limit: usize) -> StoreResult<(Vec<SearchHit>, u64)> {
        self.search_messages_filtered(query, limit, None, false)
    }

    /// Searches message content with optional `role` and `has_code` constraints
    /// applied before `LIMIT`, returning up to `limit` hits ranked by BM25 (best
    /// first, breaking ties by newest message) with highlighted snippets, plus
    /// the elapsed milliseconds.
    ///
    /// When `has_code` is `true`, only messages whose full content contains a
    /// backtick (`` ` ``, covering both inline and fenced code) are returned.
    ///
    /// Text in scripts written without spaces between words (Chinese, Japanese,
    /// Thai, …) matches at any position inside a sentence. Of such text, only the
    /// first 64 characters of the query are used; anything after is ignored.
    ///
    /// Empty or punctuation-only queries return no hits.
    pub fn search_messages_filtered(
        &self,
        query: &str,
        limit: usize,
        role: Option<Role>,
        has_code: bool,
    ) -> StoreResult<(Vec<SearchHit>, u64)> {
        let page = self.search_messages_page(
            query,
            limit,
            SearchOptions {
                role,
                has_code,
                ..SearchOptions::default()
            },
        )?;
        Ok((page.hits, page.elapsed_ms))
    }

    /// Searches message content with full filtering, sorting, conversation
    /// grouping, and offset paging metadata.
    ///
    /// Fetches `limit + 1` rows internally to report [`SearchPage::has_more`]
    /// without running a separate `COUNT(*)` scan. Trailing terms past
    /// [`MAX_TERMS`] or unspaced-script characters past [`MAX_UNSPACED_CHARS`]
    /// set [`SearchPage::query_truncated`].
    pub fn search_messages_page(
        &self,
        query: &str,
        limit: usize,
        options: SearchOptions,
    ) -> StoreResult<SearchPage> {
        let started = Instant::now();
        let unspaced_cut = truncate_unspaced_query(query);
        let unspaced_truncated = unspaced_cut.len() < query.len();
        let (terms, terms_truncated) = quoted_terms_checked(unspaced_cut);
        let query_truncated = unspaced_truncated || terms_truncated;
        if terms.is_empty() || limit == 0 {
            return Ok(SearchPage {
                hits: Vec::new(),
                has_more: false,
                elapsed_ms: elapsed_ms(started),
                query_truncated: false,
            });
        }
        let tag_sql = match options.tag.as_deref() {
            Some(raw) => match normalize_tag(raw) {
                Some(norm) => Some(norm),
                None => {
                    return Ok(SearchPage {
                        hits: Vec::new(),
                        has_more: false,
                        elapsed_ms: elapsed_ms(started),
                        query_truncated,
                    });
                }
            },
            None => None,
        };
        let folder_sql = options.folder_id.map(|id| id.to_string());
        let expr = terms.join(" ");
        // Tokenize the query the way the index triggers tokenize content. Spaces
        // are only added inside the quoted phrases, so the expression stays valid.
        let separated = separate_unspaced_scripts(&expr);
        let title_expr = separated.clone().into_owned();
        let expr = match separated {
            // Rows that are not converted yet still hold the text as written, so ask
            // for that form too. Otherwise the update would hide matches until then.
            Cow::Owned(separated) if self.search_reindex_progress()?.is_some() => {
                format!("({expr}) OR ({separated})")
            }
            separated => separated.into_owned(),
        };
        let match_finder = MatchFinder::new(&terms)?;
        let role_sql = options.role.as_ref().map(enum_to_string).transpose()?;
        let conv_sql = options.conversation_id.map(|id| id.to_string());
        let include_titles = role_sql.is_none() && !options.has_code && conv_sql.is_none();

        // Pin a single DEFERRED WAL read snapshot so `has_archived_conversations`,
        // `load_excluded_archived_rowids`, title/message/overflow queries, and counts
        // all observe consistent state with zero write-lock contention.
        let (hits, has_more) = self.with_read_snapshot(|conn| {
            let effective_archived = match options.archived {
                SearchArchivedScope::Include => SearchArchivedScope::Include,
                SearchArchivedScope::Exclude => {
                    if has_archived_conversations(conn)? {
                        SearchArchivedScope::Exclude
                    } else {
                        SearchArchivedScope::Include
                    }
                }
                SearchArchivedScope::Only => {
                    if has_archived_conversations(conn)? {
                        SearchArchivedScope::Only
                    } else {
                        return Ok((Vec::new(), false));
                    }
                }
            };
            let conv_filter = ConvSearchFilter {
                archived: effective_archived,
                tag: tag_sql.as_deref(),
                folder_id: folder_sql.as_deref(),
            };

            if !include_titles {
                return query_message_hits_page(
                    conn,
                    &expr,
                    &match_finder,
                    role_sql.as_deref(),
                    conv_sql.as_deref(),
                    conv_filter,
                    options.has_code,
                    options.sort,
                    options.group_by_conversation,
                    options.offset,
                    limit,
                );
            }

            let title_probe = query_title_rows(
                conn,
                &title_expr,
                options.sort,
                conv_filter,
                MAX_TITLE_HITS.saturating_add(1),
                0,
            )?;
            let has_overflow_titles = title_probe.len() > MAX_TITLE_HITS;
            let prefix_len = title_probe.len().min(MAX_TITLE_HITS);
            let prefix_start = options.offset.min(prefix_len);
            let prefix_take = (prefix_len - prefix_start).min(limit);
            let mut hits = build_title_hits(
                &title_probe[prefix_start..prefix_start + prefix_take],
                &match_finder,
            )?;
            let remaining = limit - prefix_take;
            let msg_offset = options.offset.saturating_sub(prefix_len);

            if remaining == 0 {
                let has_more = prefix_start + prefix_take < prefix_len
                    || has_overflow_titles
                    || !query_message_hits_page(
                        conn,
                        &expr,
                        &match_finder,
                        None,
                        None,
                        conv_filter,
                        false,
                        options.sort,
                        options.group_by_conversation,
                        0,
                        1,
                    )?
                    .0
                    .is_empty();
                return Ok((hits, has_more));
            }

            let (msg_hits, msg_has_more) = query_message_hits_page(
                conn,
                &expr,
                &match_finder,
                None,
                None,
                conv_filter,
                false,
                options.sort,
                options.group_by_conversation,
                msg_offset,
                remaining,
            )?;
            let msg_returned = msg_hits.len();
            hits.extend(msg_hits);
            if msg_has_more || !has_overflow_titles {
                return Ok((hits, msg_has_more));
            }

            // Overflow titles (beyond MAX_TITLE_HITS) trail after message hits so paging stays
            // duplicate- and skip-free while still prioritizing up to MAX_TITLE_HITS titles first.
            let overflow_offset = if msg_offset == 0 || msg_returned > 0 {
                MAX_TITLE_HITS
            } else {
                let total_msgs = count_matching_messages(
                    conn,
                    &expr,
                    conv_filter,
                    options.group_by_conversation,
                )?;
                MAX_TITLE_HITS.saturating_add(msg_offset.saturating_sub(total_msgs))
            };
            let slots_left = limit - hits.len();
            if slots_left == 0 {
                let extra = query_title_rows(
                    conn,
                    &title_expr,
                    options.sort,
                    conv_filter,
                    1,
                    overflow_offset,
                )?;
                return Ok((hits, !extra.is_empty()));
            }
            let overflow_rows = query_title_rows(
                conn,
                &title_expr,
                options.sort,
                conv_filter,
                slots_left.saturating_add(1),
                overflow_offset,
            )?;
            let has_more = overflow_rows.len() > slots_left;
            hits.extend(build_title_hits(
                &overflow_rows[..overflow_rows.len().min(slots_left)],
                &match_finder,
            )?);
            Ok((hits, has_more))
        })?;

        Ok(SearchPage {
            hits,
            has_more,
            elapsed_ms: elapsed_ms(started),
            query_truncated,
        })
    }

    /// Returns `None` if [`Self::search_messages`] covers every message, or roughly how
    /// many percent of the messages stored before schema version 9 are converted while
    /// [`Self::reindex_unspaced_text_batch`] still has work to do.
    ///
    /// Read it before searching, not after: otherwise the conversion may finish in
    /// between, and an incomplete result would pass for a complete one.
    pub fn search_reindex_progress(&self) -> StoreResult<Option<u8>> {
        self.with_read_conn(|conn| {
            let Some(raw) = get_setting_tx(conn, REINDEX_BEFORE_SETTING_KEY)? else {
                return Ok(None);
            };
            // Rows are visited from the highest `seq` down, so the saved bound also
            // tells the progress after a restart.
            let newest: Option<i64> =
                conn.query_row("SELECT MAX(seq) FROM messages", [], |r| r.get(0))?;
            let end = newest.unwrap_or(0).max(0).saturating_add(1);
            let before = raw.parse::<i64>().unwrap_or(end).clamp(0, end);
            let percent = i128::from(end - before) * 100 / i128::from(end);
            Ok(Some(u8::try_from(percent).unwrap_or(100)))
        })
    }

    /// Converts the next batch of search index rows written before schema version 9
    /// to one token per unspaced-script character, newest messages first.
    ///
    /// Call it repeatedly until [`ReindexBatch::finished`], with pauses in between
    /// so other writers get their turn. Each batch commits together with its
    /// progress, so stopping at any point is safe and a later call, also after a
    /// restart, carries on from there. Until then, searches for such text can miss
    /// messages that have not been visited yet. Message rows are never modified.
    pub fn reindex_unspaced_text_batch(&self) -> StoreResult<ReindexBatch> {
        const DONE: ReindexBatch = ReindexBatch {
            updated: 0,
            finished: true,
        };
        // Nearly every launch ends here, without taking the write lock.
        if self.get_setting(REINDEX_BEFORE_SETTING_KEY)?.is_none() {
            return Ok(DONE);
        }
        self.with_tx(|tx| {
            // Read again under the write lock: another process may have advanced it.
            let Some(raw) = get_setting_tx(tx, REINDEX_BEFORE_SETTING_KEY)? else {
                return Ok(DONE);
            };
            // Visiting a row twice is harmless, so start over on a damaged value.
            let before = raw.parse::<i64>().unwrap_or(i64::MAX);

            let mut lowest = None;
            let mut visited = 0;
            let mut chars = 0;
            {
                let mut stmt = tx.prepare(
                    "SELECT rowid, length(content) FROM messages_fts
                     WHERE rowid < ?1 ORDER BY rowid DESC",
                )?;
                let mut rows = stmt.query(params![before])?;
                while visited < REINDEX_BATCH_ROWS
                    && chars < REINDEX_BATCH_CHARS
                    && let Some(row) = rows.next()?
                {
                    lowest = Some(row.get::<_, i64>(0)?);
                    chars += row.get::<_, i64>(1)?;
                    visited += 1;
                }
            }
            let Some(lowest) = lowest else {
                tx.execute(
                    "DELETE FROM app_settings WHERE key = ?1",
                    params![REINDEX_BEFORE_SETTING_KEY],
                )?;
                return Ok(DONE);
            };
            let updated = tx.execute(
                "UPDATE messages_fts SET content = shale_fts_text(content)
                 WHERE rowid >= ?1 AND rowid < ?2 AND shale_fts_text(content) != content",
                params![lowest, before],
            )?;
            set_setting_tx(tx, REINDEX_BEFORE_SETTING_KEY, &lowest.to_string())?;
            Ok(ReindexBatch {
                updated,
                finished: false,
            })
        })
    }

    /// Merges FTS5 b-tree segments for optimal full-text query latency after bulk writes.
    pub fn optimize_fts(&self) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
                [],
            )?;
            conn.execute(
                "INSERT INTO conversations_fts(conversations_fts) VALUES('optimize')",
                [],
            )?;
            Ok(())
        })
    }
}

fn optional_text_ref<'a>(value: ValueRef<'a>) -> rusqlite::Result<&'a str> {
    match value {
        ValueRef::Null => Ok(""),
        _ => Ok(value.as_str()?),
    }
}

fn parse_search_tags(tags_json: &str) -> StoreResult<Vec<String>> {
    if tags_json == "[]" || tags_json.is_empty() {
        return Ok(Vec::new());
    }
    parse_json("search tags", tags_json)
}

fn has_archived_conversations(conn: &Connection) -> StoreResult<bool> {
    let mut stmt = conn.prepare_cached("SELECT 1 FROM conversations WHERE archived = 1 LIMIT 1")?;
    Ok(stmt.query_row([], |_| Ok(())).optional()?.is_some())
}

/// Loads up to [`MAX_FAST_PATH_EXCLUDED_ARCHIVED_ROWS`] message rowids belonging to
/// archived conversations using covering indexes (`idx_conversations_archived` and
/// `idx_messages_conversation`). Returns `None` if more archived messages exist so the
/// caller falls back to the SQL-filtered path.
fn load_excluded_archived_rowids(conn: &Connection) -> StoreResult<Option<Vec<i64>>> {
    let limit =
        i64::try_from(MAX_FAST_PATH_EXCLUDED_ARCHIVED_ROWS.saturating_add(1)).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare_cached(
        "SELECT m.seq
         FROM conversations c
         JOIN messages m ON m.conversation_id = c.id
         WHERE c.archived = 1
         LIMIT ?1",
    )?;
    let mut rows = stmt.query(params![limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if out.len() >= MAX_FAST_PATH_EXCLUDED_ARCHIVED_ROWS {
            return Ok(None);
        }
        out.push(row.get(0)?);
    }
    out.sort_unstable();
    Ok(Some(out))
}

struct TitleRow {
    conv_id: String,
    title: String,
    updated_at: i64,
    archived: bool,
    folder_id: Option<String>,
    tags_json: String,
}

fn query_title_rows(
    conn: &rusqlite::Connection,
    title_expr: &str,
    sort: SearchSort,
    conv_filter: ConvSearchFilter<'_>,
    limit: usize,
    offset: usize,
) -> StoreResult<Vec<TitleRow>> {
    let sql = build_title_search_sql(
        sort,
        conv_filter.archived,
        conv_filter.tag.is_some(),
        conv_filter.folder_id.is_some(),
    );
    let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
    let offset_sql = i64::try_from(offset).unwrap_or(i64::MAX);
    let mut sql_params: Vec<SqlValue> = vec![
        SqlValue::Text(title_expr.to_owned()),
        SqlValue::Integer(limit_sql),
        SqlValue::Integer(offset_sql),
    ];
    if let Some(tag) = conv_filter.tag {
        sql_params.push(SqlValue::Text(tag.to_owned()));
    }
    if let Some(folder_id) = conv_filter.folder_id {
        sql_params.push(SqlValue::Text(folder_id.to_owned()));
    }
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(sql_params))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(TitleRow {
            conv_id: row.get(0)?,
            title: row.get(1)?,
            updated_at: row.get(2)?,
            archived: row.get(3)?,
            folder_id: row.get(4)?,
            tags_json: row.get(5)?,
        });
    }
    Ok(out)
}

fn build_title_hits(rows: &[TitleRow], match_finder: &MatchFinder) -> StoreResult<Vec<SearchHit>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let snippet = build_highlighted_snippet(&row.title, &match_finder.find(&row.title)?);
        out.push(SearchHit {
            conversation_id: row
                .conv_id
                .parse()
                .map_err(|e| StoreError::corrupt("search conversation id", e))?,
            conversation_title: row.title.clone(),
            message_id: None,
            snippet,
            role: Role::System,
            created_at: from_micros("search updated_at", row.updated_at)?,
            has_code: false,
            source: SearchHitSource::Title,
            more_in_conversation: 0,
            archived: row.archived,
            folder_id: parse_opt_id("search folder id", row.folder_id.clone())?,
            tags: parse_search_tags(&row.tags_json)?,
        });
    }
    Ok(out)
}

fn count_matching_messages(
    conn: &rusqlite::Connection,
    expr: &str,
    conv_filter: ConvSearchFilter<'_>,
    group_by_conversation: bool,
) -> StoreResult<usize> {
    let sql = build_count_messages_sql(
        conv_filter.archived,
        conv_filter.tag.is_some(),
        conv_filter.folder_id.is_some(),
        group_by_conversation,
    );
    let mut sql_params: Vec<SqlValue> = vec![SqlValue::Text(expr.to_owned())];
    if let Some(tag) = conv_filter.tag {
        sql_params.push(SqlValue::Text(tag.to_owned()));
    }
    if let Some(folder_id) = conv_filter.folder_id {
        sql_params.push(SqlValue::Text(folder_id.to_owned()));
    }
    let mut stmt = conn.prepare_cached(&sql)?;
    let count: i64 = stmt.query_row(params_from_iter(sql_params), |row| row.get(0))?;
    Ok(usize::try_from(count).unwrap_or(usize::MAX))
}

#[allow(clippy::too_many_arguments)]
fn query_message_hits_page(
    conn: &rusqlite::Connection,
    expr: &str,
    match_finder: &MatchFinder,
    role_sql: Option<&str>,
    conv_sql: Option<&str>,
    conv_filter: ConvSearchFilter<'_>,
    has_code: bool,
    sort: SearchSort,
    group_by_conversation: bool,
    offset: usize,
    limit: usize,
) -> StoreResult<(Vec<SearchHit>, bool)> {
    if limit == 0 {
        return Ok((Vec::new(), false));
    }
    let base_unfiltered_relevance = role_sql.is_none()
        && !has_code
        && conv_sql.is_none()
        && !group_by_conversation
        && sort == SearchSort::Relevance;
    if base_unfiltered_relevance {
        if conv_filter.is_unfiltered() {
            return query_unfiltered_relevance_page(conn, expr, match_finder, limit, offset, None);
        }
        if conv_filter.archived == SearchArchivedScope::Exclude
            && conv_filter.tag.is_none()
            && conv_filter.folder_id.is_none()
            && let Some(excluded) = load_excluded_archived_rowids(conn)?
        {
            return query_unfiltered_relevance_page(
                conn,
                expr,
                match_finder,
                limit,
                offset,
                Some(&excluded),
            );
        }
    }

    let limit_sql = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let offset_sql = i64::try_from(offset).unwrap_or(i64::MAX);
    let sql = build_search_sql(
        role_sql.is_some(),
        has_code,
        conv_sql.is_some(),
        conv_filter.archived,
        conv_filter.tag.is_some(),
        conv_filter.folder_id.is_some(),
        sort,
        group_by_conversation,
    );
    let mut sql_params: Vec<SqlValue> = vec![
        SqlValue::Text(expr.to_owned()),
        SqlValue::Integer(limit_sql),
        SqlValue::Integer(offset_sql),
    ];
    if let Some(role_str) = role_sql {
        sql_params.push(SqlValue::Text(role_str.to_owned()));
    }
    if let Some(conv_str) = conv_sql {
        sql_params.push(SqlValue::Text(conv_str.to_owned()));
    }
    if let Some(tag_str) = conv_filter.tag {
        sql_params.push(SqlValue::Text(tag_str.to_owned()));
    }
    if let Some(folder_str) = conv_filter.folder_id {
        sql_params.push(SqlValue::Text(folder_str.to_owned()));
    }
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(sql_params))?;
    collect_message_hit_rows(conn, &mut rows, match_finder, limit, group_by_conversation)
}

#[derive(Clone, Copy)]
struct RankEntry {
    rank: f64,
    rowid: i64,
}

impl PartialEq for RankEntry {
    fn eq(&self, other: &Self) -> bool {
        self.rank.to_bits() == other.rank.to_bits() && self.rowid == other.rowid
    }
}

impl Eq for RankEntry {}

impl PartialOrd for RankEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Max-heap by rank (worst/largest rank sits at `peek()`), then rowid.
        self.rank
            .total_cmp(&other.rank)
            .then_with(|| self.rowid.cmp(&other.rowid))
    }
}

fn pop_cutoff_run(
    better: &mut std::collections::BinaryHeap<RankEntry>,
    cutoff_rowids: &mut Vec<i64>,
) -> f64 {
    cutoff_rowids.clear();
    let Some(worst) = better.pop() else {
        return f64::INFINITY;
    };
    let cutoff = worst.rank;
    cutoff_rowids.push(worst.rowid);
    while let Some(peek) = better.peek() {
        if peek.rank.total_cmp(&cutoff) == std::cmp::Ordering::Equal {
            cutoff_rowids.push(peek.rowid);
            better.pop();
        } else {
            break;
        }
    }
    cutoff
}

fn build_in_placeholders(count: usize) -> String {
    let mut s = String::with_capacity(count.saturating_mul(2).saturating_sub(1));
    for i in 0..count {
        if i > 0 {
            s.push(',');
        }
        s.push('?');
    }
    s
}

fn fetch_created_at_batch(
    conn: &rusqlite::Connection,
    rowids: &mut [i64],
) -> StoreResult<Vec<(i64, i64)>> {
    // Sorting lets each IN-list chunk walk the `messages` B-tree in ascending rowid order.
    rowids.sort_unstable();
    let mut out = Vec::with_capacity(rowids.len());
    for chunk in rowids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = build_in_placeholders(chunk.len());
        let sql = format!("SELECT seq, created_at FROM messages WHERE seq IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            out.push((row.get(0)?, row.get(1)?));
        }
    }
    out.sort_unstable_by_key(|&(seq, _)| seq);
    Ok(out)
}

fn lookup_created_at(timestamps: &[(i64, i64)], rowid: i64) -> i64 {
    timestamps
        .binary_search_by_key(&rowid, |&(seq, _)| seq)
        .ok()
        .map_or(i64::MIN, |idx| timestamps[idx].1)
}

fn fetch_messages_by_rowids(
    conn: &rusqlite::Connection,
    page_rowids: &[i64],
    match_finder: &MatchFinder,
) -> StoreResult<Vec<SearchHit>> {
    if page_rowids.is_empty() {
        return Ok(Vec::new());
    }
    let mut slots: Vec<Option<SearchHit>> = (0..page_rowids.len()).map(|_| None).collect();
    let pos_map = (page_rowids.len() > 128).then(|| {
        page_rowids
            .iter()
            .enumerate()
            .map(|(i, &r)| (r, i))
            .collect::<std::collections::HashMap<_, _>>()
    });
    // Query in ascending rowid order while keeping `slots` aligned to `page_rowids`.
    let mut sorted_rowids = page_rowids.to_vec();
    sorted_rowids.sort_unstable();
    for chunk in sorted_rowids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = build_in_placeholders(chunk.len());
        let sql = format!(
            "SELECT m.id, m.conversation_id, c.title,
                    m.content, m.reasoning, m.tool_calls_json, m.attachments_json,
                    m.role, m.created_at,
                    instr(m.content, '`') > 0,
                    1,
                    c.archived, c.folder_id, c.tags_json,
                    m.seq
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             WHERE m.seq IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(14)?;
            let hit = read_message_hit_row(conn, row, match_finder, false)?;
            let slot_idx = if let Some(map) = &pos_map {
                map.get(&seq).copied()
            } else {
                page_rowids.iter().position(|&r| r == seq)
            };
            if let Some(idx) = slot_idx {
                slots[idx] = Some(hit);
            }
        }
    }
    Ok(slots.into_iter().flatten().collect())
}

/// Fast path for unfiltered `SearchSort::Relevance` (`!group_by_conversation`).
///
/// Executes a single FTS5 scan (`SELECT rowid, rank FROM messages_fts WHERE
/// messages_fts MATCH ?1`) with no SQLite sorter and no second `MATCH` pass.
/// Rows strictly worse than the `offset + limit` rank cutoff are discarded in
/// Rust without touching `messages`. When `excluded_rowids` is provided (sorted
/// ascending, populated from covering indexes for archived chats), matching
/// rowids are skipped in-stream. Only tied rows overlapping the requested
/// page fetch `created_at` (batched in ascending `seq` order), and only the
/// final page rows join `messages` and `conversations` in a single batched query.
fn query_unfiltered_relevance_page(
    conn: &rusqlite::Connection,
    expr: &str,
    match_finder: &MatchFinder,
    limit: usize,
    offset: usize,
    excluded_rowids: Option<&[i64]>,
) -> StoreResult<(Vec<SearchHit>, bool)> {
    let needed = offset.saturating_add(limit);
    let mut better: std::collections::BinaryHeap<RankEntry> =
        std::collections::BinaryHeap::with_capacity(needed.min(1024));
    let mut cutoff_rowids: Vec<i64> = Vec::new();
    let mut cutoff = f64::INFINITY;
    let mut cutoff_set = false;
    let mut has_more = false;

    {
        let mut stmt = conn.prepare_cached(SQL_SEARCH_UNFILTERED_FTS_STREAM)?;
        let mut rows = stmt.query(params![expr])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            if let Some(excluded) = excluded_rowids
                && !excluded.is_empty()
                && excluded.binary_search(&rowid).is_ok()
            {
                continue;
            }
            let raw_rank: f64 = row.get(1)?;
            let rank = if raw_rank == 0.0 { 0.0 } else { raw_rank };

            if cutoff_set {
                match rank.total_cmp(&cutoff) {
                    std::cmp::Ordering::Greater => has_more = true,
                    std::cmp::Ordering::Equal => cutoff_rowids.push(rowid),
                    std::cmp::Ordering::Less => {
                        if better.len() + 1 < needed {
                            better.push(RankEntry { rank, rowid });
                        } else {
                            has_more = true;
                            better.push(RankEntry { rank, rowid });
                            cutoff = pop_cutoff_run(&mut better, &mut cutoff_rowids);
                        }
                    }
                }
            } else {
                better.push(RankEntry { rank, rowid });
                if better.len() == needed {
                    cutoff_set = true;
                    cutoff = pop_cutoff_run(&mut better, &mut cutoff_rowids);
                }
            }
        }
    }

    let total_kept = better.len().saturating_add(cutoff_rowids.len());
    let has_more = has_more || total_kept > needed;
    if total_kept == 0 || offset >= total_kept {
        return Ok((Vec::new(), false));
    }

    let mut sorted = better.into_vec();
    sorted.sort_unstable();

    let mut tied_rowids: Vec<i64> = Vec::new();
    let mut run_start = 0usize;
    while run_start < sorted.len() {
        let rank = sorted[run_start].rank;
        let mut run_end = run_start + 1;
        while run_end < sorted.len()
            && sorted[run_end].rank.total_cmp(&rank) == std::cmp::Ordering::Equal
        {
            run_end += 1;
        }
        if run_end - run_start > 1 && run_end > offset {
            tied_rowids.extend(sorted[run_start..run_end].iter().map(|e| e.rowid));
        }
        run_start = run_end;
    }
    if cutoff_rowids.len() > 1 {
        tied_rowids.extend_from_slice(&cutoff_rowids);
    }

    if !tied_rowids.is_empty() {
        let timestamps = fetch_created_at_batch(conn, &mut tied_rowids)?;
        let mut run_start = 0usize;
        while run_start < sorted.len() {
            let rank = sorted[run_start].rank;
            let mut run_end = run_start + 1;
            while run_end < sorted.len()
                && sorted[run_end].rank.total_cmp(&rank) == std::cmp::Ordering::Equal
            {
                run_end += 1;
            }
            if run_end - run_start > 1 && run_end > offset {
                sorted[run_start..run_end].sort_unstable_by(|a, b| {
                    lookup_created_at(&timestamps, b.rowid)
                        .cmp(&lookup_created_at(&timestamps, a.rowid))
                        .then_with(|| b.rowid.cmp(&a.rowid))
                });
            }
            run_start = run_end;
        }
        if cutoff_rowids.len() > 1 {
            cutoff_rowids.sort_unstable_by(|&a, &b| {
                lookup_created_at(&timestamps, b)
                    .cmp(&lookup_created_at(&timestamps, a))
                    .then_with(|| b.cmp(&a))
            });
        }
    }

    let page_end = needed.min(total_kept);
    let mut page_rowids = Vec::with_capacity(page_end.saturating_sub(offset));
    if offset < sorted.len() {
        let sorted_end = page_end.min(sorted.len());
        page_rowids.extend(sorted[offset..sorted_end].iter().map(|e| e.rowid));
    }
    if page_end > sorted.len() {
        let cutoff_start = offset.saturating_sub(sorted.len());
        let cutoff_end = page_end - sorted.len();
        page_rowids.extend_from_slice(&cutoff_rowids[cutoff_start..cutoff_end]);
    }

    let hits = fetch_messages_by_rowids(conn, &page_rowids, match_finder)?;
    Ok((hits, has_more))
}

fn collect_message_hit_rows(
    conn: &Connection,
    rows: &mut rusqlite::Rows<'_>,
    match_finder: &MatchFinder,
    limit: usize,
    group_by_conversation: bool,
) -> StoreResult<(Vec<SearchHit>, bool)> {
    let mut hits = Vec::new();
    let mut has_more = false;
    while let Some(row) = rows.next()? {
        if hits.len() == limit {
            has_more = true;
            break;
        }
        hits.push(read_message_hit_row(
            conn,
            row,
            match_finder,
            group_by_conversation,
        )?);
    }
    Ok((hits, has_more))
}

fn read_message_hit_row(
    conn: &Connection,
    row: &rusqlite::Row<'_>,
    match_finder: &MatchFinder,
    group_by_conversation: bool,
) -> StoreResult<SearchHit> {
    // Built per row, so only one message's text is held at a time.
    let content = row.get_ref(3)?.as_str().map_err(rusqlite::Error::from)?;
    let reasoning = optional_text_ref(row.get_ref(4)?)?;
    let tool_json = row.get_ref(5)?.as_str().map_err(rusqlite::Error::from)?;
    let attachment_json = row.get_ref(6)?.as_str().map_err(rusqlite::Error::from)?;
    let (source, snippet) = resolve_hit_source_and_snippet(
        conn,
        match_finder,
        content,
        reasoning,
        tool_json,
        attachment_json,
    )?;
    let hit_has_code: bool = row.get(9)?;
    let more_in_conversation = if group_by_conversation {
        let conv_hits: i64 = row.get(10)?;
        usize::try_from(conv_hits.saturating_sub(1)).unwrap_or(0)
    } else {
        0
    };
    let archived: bool = row.get(11)?;
    let folder_id = parse_opt_id("search folder id", row.get(12)?)?;
    let tags = parse_search_tags(optional_text_ref(row.get_ref(13)?)?)?;
    Ok(SearchHit {
        conversation_id: row
            .get::<_, String>(1)?
            .parse()
            .map_err(|e| StoreError::corrupt("search conversation id", e))?,
        conversation_title: row.get(2)?,
        message_id: Some(
            row.get::<_, String>(0)?
                .parse()
                .map_err(|e| StoreError::corrupt("search message id", e))?,
        ),
        snippet,
        role: enum_from_string("search role", &row.get::<_, String>(7)?)?,
        created_at: from_micros("search created_at", row.get(8)?)?,
        has_code: hit_has_code,
        source,
        more_in_conversation,
        archived,
        folder_id,
        tags,
    })
}

fn resolve_hit_source_and_snippet(
    conn: &Connection,
    match_finder: &MatchFinder,
    content: &str,
    reasoning: &str,
    tool_json: &str,
    attachment_json: &str,
) -> StoreResult<(SearchHitSource, String)> {
    let content_matches = match_finder.find(content)?;
    if !content_matches.is_empty() {
        return Ok((
            SearchHitSource::Content,
            build_highlighted_snippet(content, &content_matches),
        ));
    }

    if !reasoning.is_empty() {
        let reasoning_matches = match_finder.find(reasoning)?;
        if !reasoning_matches.is_empty() {
            return Ok((
                SearchHitSource::Reasoning,
                build_highlighted_snippet(reasoning, &reasoning_matches),
            ));
        }
    }

    if tool_json.len() > 2 && tool_json.trim() != "[]" {
        let tool_text = extract_tool_calls_fts_text(tool_json);
        if !tool_text.is_empty() {
            let tool_matches = match_finder.find(&tool_text)?;
            if !tool_matches.is_empty() {
                return Ok((
                    SearchHitSource::ToolOutput,
                    build_highlighted_snippet(&tool_text, &tool_matches),
                ));
            }
        }
    }

    if attachment_json.len() > 2 && attachment_json.trim() != "[]" {
        let attachment_text = extract_attachments_fts_text_conn(conn, attachment_json);
        if !attachment_text.is_empty() {
            let attachment_matches = match_finder.find(&attachment_text)?;
            if !attachment_matches.is_empty() {
                return Ok((
                    SearchHitSource::Attachment,
                    build_highlighted_snippet(&attachment_text, &attachment_matches),
                ));
            }
        }
    }

    Ok((
        SearchHitSource::Content,
        build_highlighted_snippet(content, &[]),
    ))
}

/// Cuts `query` before its unspaced-script character number
/// `MAX_UNSPACED_CHARS + 1`. A shorter query can only match more, never miss.
fn truncate_unspaced_query(query: &str) -> &str {
    query
        .char_indices()
        .filter(|&(_, c)| is_unspaced_script(c))
        .nth(MAX_UNSPACED_CHARS)
        .map_or(query, |(end, _)| &query[..end])
}

/// Returns `(byte_len, char_count)` for the longest prefix of `s` containing at
/// most `max_chars` Unicode scalar values.
fn take_prefix_chars(s: &str, max_chars: usize) -> (usize, usize) {
    if max_chars == 0 || s.is_empty() {
        return (0, 0);
    }
    let mut count = 0usize;
    for (idx, ch) in s.char_indices() {
        count += 1;
        if count == max_chars {
            return (idx + ch.len_utf8(), count);
        }
    }
    (s.len(), count)
}

/// Returns `(start_byte, char_count)` for the longest suffix of `s` containing
/// at most `max_chars` Unicode scalar values.
fn take_suffix_chars(s: &str, max_chars: usize) -> (usize, usize) {
    if max_chars == 0 || s.is_empty() {
        return (s.len(), 0);
    }
    let mut count = 0usize;
    for (idx, _) in s.char_indices().rev() {
        count += 1;
        if count == max_chars {
            return (idx, count);
        }
    }
    (0, count)
}

/// Renders `content[window]` on one line, with every range of `matches` inside it
/// enclosed in markers and an ellipsis on each side where text was cut off.
/// `matches` must be sorted and must not overlap.
fn render_snippet(content: &str, window: Range<usize>, matches: &[Range<usize>]) -> String {
    let mut out = String::with_capacity(window.len() + 16);
    if !content[..window.start].trim().is_empty() {
        out.push('…');
    }
    let mut upcoming = matches.iter();
    let mut current = upcoming.next();
    let mut is_open = false;
    let mut wrote_text = false;
    let mut pending_space = false;
    for (offset, c) in content[window.clone()].char_indices() {
        let pos = window.start + offset;
        while current.is_some_and(|m| m.end <= pos) {
            if std::mem::take(&mut is_open) {
                out.push(SNIPPET_CLOSE);
            }
            current = upcoming.next();
        }
        if c.is_whitespace() {
            pending_space = wrote_text;
            continue;
        }
        // The text's own marker characters would be read as match boundaries.
        if matches!(c, SNIPPET_OPEN | SNIPPET_CLOSE) {
            continue;
        }
        if std::mem::take(&mut pending_space) {
            out.push(' ');
        }
        if !is_open && current.is_some_and(|m| m.contains(&pos)) {
            out.push(SNIPPET_OPEN);
            is_open = true;
        }
        out.push(c);
        wrote_text = true;
    }
    if is_open {
        out.push(SNIPPET_CLOSE);
    }
    if !content[window.end..].trim().is_empty() {
        out.push('…');
    }
    out
}

/// Builds an excerpt of at most [`SNIPPET_MAX_CHARS`] around the first of
/// `matches`, or of the beginning of `content` if there is none.
fn build_highlighted_snippet(content: &str, matches: &[Range<usize>]) -> String {
    let text_start = content.len() - content.trim_start().len();
    if text_start == content.len() {
        return String::new();
    }
    let first = matches.first().cloned().unwrap_or(text_start..text_start);

    // Whole words, when they fit. Only words that can be shown are looked at, because
    // the text can be very long.
    let word_range = |word: &str| {
        let start = word.as_ptr() as usize - content.as_ptr() as usize;
        start..start + word.len()
    };
    let match_word_start = content[..first.start]
        .trim_end_matches(|c: char| !c.is_whitespace())
        .len();
    let mut words: Vec<Range<usize>> = content[..match_word_start]
        .split_whitespace()
        .rev()
        .take(SNIPPET_TOKENS)
        .map(word_range)
        .collect();
    words.reverse();
    let match_word = words.len();
    words.extend(
        content[match_word_start..]
            .split_whitespace()
            .take(SNIPPET_TOKENS)
            .map(word_range),
    );
    let end = (match_word.saturating_sub(SNIPPET_TOKENS / 3) + SNIPPET_TOKENS).min(words.len());
    let start = end.saturating_sub(SNIPPET_TOKENS);
    let word_bytes: usize = words[start..end].iter().map(Range::len).sum();
    // No character is longer than 4 bytes, so more than this cannot fit.
    if word_bytes <= SNIPPET_MAX_CHARS * 4 {
        let snippet = render_snippet(content, words[start].start..words[end - 1].end, matches);
        if snippet.chars().count() <= SNIPPET_MAX_CHARS {
            return snippet;
        }
    }

    // Otherwise a window of characters centred on the first match, less two
    // ellipses and two markers.
    let budget = SNIPPET_MAX_CHARS - 4;
    let (match_len, match_chars) = take_prefix_chars(&content[first.clone()], budget);
    let shown_match = first.start..first.start + match_len;
    let context = budget - match_chars;
    let (_, left_chars) = take_suffix_chars(&content[..shown_match.start], context / 2);
    let (right_len, right_chars) =
        take_prefix_chars(&content[shown_match.end..], context - left_chars);
    let (window_start, _) = take_suffix_chars(&content[..shown_match.start], context - right_chars);
    render_snippet(
        content,
        window_start..shown_match.end + right_len,
        std::slice::from_ref(&shown_match),
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{
        SNIPPET_CLOSE, SNIPPET_MAX_CHARS, SNIPPET_OPEN, build_highlighted_snippet,
        sanitize_fts_query,
    };

    #[test]
    fn sanitizer_quotes_terms_and_neutralises_operators() {
        assert_eq!(
            sanitize_fts_query("hello world").as_deref(),
            Some("\"hello\" \"world\"")
        );
        assert_eq!(sanitize_fts_query("a-b").as_deref(), Some("\"a-b\""));
        assert_eq!(
            sanitize_fts_query("foo OR bar").as_deref(),
            Some("\"foo\" \"OR\" \"bar\"")
        );
        assert_eq!(sanitize_fts_query("NEAR(").as_deref(), Some("\"NEAR(\""));
        assert_eq!(
            sanitize_fts_query("\"exact phrase\"").as_deref(),
            Some("\"exact phrase\"")
        );
        assert_eq!(sanitize_fts_query("pre*").as_deref(), Some("\"pre\"*"));
        assert_eq!(
            sanitize_fts_query("\"unbalanced").as_deref(),
            Some("\"unbalanced\"")
        );
        assert_eq!(
            sanitize_fts_query("col:val").as_deref(),
            Some("\"col:val\"")
        );
    }

    #[test]
    fn sanitizer_drops_unsearchable_input() {
        assert_eq!(sanitize_fts_query(""), None);
        assert_eq!(sanitize_fts_query("   "), None);
        assert_eq!(sanitize_fts_query("- * \"\" ()"), None);
        assert_eq!(sanitize_fts_query("\0"), None);
    }

    #[test]
    fn snippet_caps_whitespace_free_and_unicode_blobs() {
        let marked_needle = format!("{SNIPPET_OPEN}needle{SNIPPET_CLOSE}");
        let ascii_blob = format!("{}-needle-{}", "a".repeat(10_000), "b".repeat(10_000));
        // CJK + emoji + Turkish capital dotted I (case folding changes UTF-8 byte length).
        let unicode_blob = format!(
            "{}İstanbul🚀needle{}",
            "漢".repeat(4_000),
            "語".repeat(4_000)
        );
        for blob in [&ascii_blob, &unicode_blob] {
            let start = blob.find("needle").unwrap();
            let snippet =
                build_highlighted_snippet(blob, std::slice::from_ref(&(start..start + 6)));
            assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
            assert!(snippet.starts_with('…'));
            assert!(snippet.ends_with('…'));
            assert!(snippet.contains(&marked_needle));

            // A match longer than the cap is cut, and no match falls back to the start.
            for whole_text in [Some(0..blob.len()), None] {
                let snippet = build_highlighted_snippet(blob, whole_text.as_slice());
                assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS);
                assert!(snippet.ends_with('…'));
                assert_eq!(snippet.starts_with(SNIPPET_OPEN), whole_text.is_some());
            }
        }
    }

    #[test]
    fn marker_characters_in_the_text_are_left_out_of_the_snippet() {
        let content = format!("{SNIPPET_CLOSE} icon {SNIPPET_OPEN} then\n  match  end");
        let start = content.find("match").unwrap();
        assert_eq!(
            build_highlighted_snippet(&content, std::slice::from_ref(&(start..start + 5))),
            format!("icon then {SNIPPET_OPEN}match{SNIPPET_CLOSE} end")
        );
    }
}
