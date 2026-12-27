//! Conversation CRUD, tree persistence, and sidebar summaries.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use shale_core::branch_choice::{BranchChoices, before_active_leaf_moves, before_message_is_added};
use shale_core::{
    Conversation, ConversationId, ConversationSummary, ConversationTree, FolderId,
    ImportedSetupOffer, LOCAL_PRIVATE_PRESET_ID, Message, MessageId, ModelBinding, ModelParams,
    PresetId, normalize_tag, normalize_tags,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::knowledge::copy_conversation_knowledge_overrides_tx;

use super::composer_drafts::{composer_draft_key, delete_composer_draft_tx};
use super::folders::load_folder;
use super::messages::{
    MESSAGE_COLUMNS, MessageRow, insert_message_tx, insert_message_without_spend_tx,
};
use super::presets::find_preset;
use super::ratings::conversation_ratings;
use super::settings::set_setting_tx;
use super::{
    enum_from_string, enum_to_string, expect_one, from_micros, is_damaged_row, opt_to_json,
    parse_id, parse_json, parse_opt_id, parse_opt_json, to_micros,
    validate_message_in_conversation, validate_parent_in_conversation,
};

pub(super) const CONVERSATION_COLUMNS_WITHOUT_TAGS: &str =
    "id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf,
     provider_id, provider_kind, model_id, endpoint_class, scanned_url, model_chosen, params_json,
     folder_context_json, archived";

pub(super) const CONVERSATION_COLUMNS: &str =
    "id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf,
     provider_id, provider_kind, model_id, endpoint_class, scanned_url, model_chosen, params_json,
     folder_context_json, archived, tags_json";

pub(super) struct ConversationRow {
    id: String,
    title: String,
    folder_id: Option<String>,
    pinned: bool,
    preset_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    active_leaf: Option<String>,
    provider_id: Option<String>,
    provider_kind: Option<String>,
    model_id: Option<String>,
    endpoint_class: Option<String>,
    scanned_url: Option<String>,
    model_chosen: bool,
    params_json: Option<String>,
    folder_context_json: Option<String>,
    archived: bool,
    tags_json: String,
}

impl ConversationRow {
    pub(super) fn read_without_tags(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            title: r.get(1)?,
            folder_id: r.get(2)?,
            pinned: r.get(3)?,
            preset_id: r.get(4)?,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
            active_leaf: r.get(7)?,
            provider_id: r.get(8)?,
            provider_kind: r.get(9)?,
            model_id: r.get(10)?,
            endpoint_class: r.get(11)?,
            scanned_url: r.get(12)?,
            model_chosen: r.get(13)?,
            params_json: r.get(14)?,
            folder_context_json: r.get(15)?,
            archived: r.get(16)?,
            tags_json: "[]".to_owned(),
        })
    }

    pub(super) fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        let mut row = Self::read_without_tags(r)?;
        row.tags_json = r.get(17)?;
        Ok(row)
    }

    pub(super) fn into_conversation(self) -> StoreResult<Conversation> {
        let model_binding = match (self.provider_kind, self.model_id) {
            (Some(kind), Some(model_id)) => Some(ModelBinding {
                provider_id: parse_opt_id("conversation provider", self.provider_id)?,
                provider: enum_from_string("conversation provider kind", &kind)?,
                model_id,
                endpoint: self
                    .endpoint_class
                    .map(|class| enum_from_string("conversation endpoint class", &class))
                    .transpose()?,
                scanned_url: self.scanned_url,
                chosen_by_user: self.model_chosen,
            }),
            _ => None,
        };
        let tags: Vec<String> = parse_json("conversation tags", &self.tags_json)?;
        Ok(Conversation {
            id: parse_id("conversation id", &self.id)?,
            title: self.title,
            folder_id: parse_opt_id("conversation folder", self.folder_id)?,
            folder_context: parse_opt_json("conversation folder setup", self.folder_context_json)?,
            pinned: self.pinned,
            archived: self.archived,
            tags,
            preset_id: parse_opt_id("conversation preset", self.preset_id)?,
            model_binding,
            model_params: parse_opt_json("conversation params", self.params_json)?,
            created_at: from_micros("conversation created_at", self.created_at)?,
            updated_at: from_micros("conversation updated_at", self.updated_at)?,
            active_leaf: parse_opt_id("conversation active_leaf", self.active_leaf)?,
        })
    }
}

pub(crate) fn conversation_exists_tx(conn: &Connection, id: ConversationId) -> StoreResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM conversations WHERE id = ?1",
            params![id.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Replaces all normalized tags for `id` in both `conversation_tags` and `conversations.tags_json`.
pub(crate) fn set_conversation_tags_tx(
    conn: &Connection,
    id: ConversationId,
    raw_tags: &[String],
) -> StoreResult<Vec<String>> {
    if !conversation_exists_tx(conn, id)? {
        return Err(StoreError::not_found("conversation", id));
    }
    let normalized = normalize_tags(raw_tags.iter().map(String::as_str));
    let id_str = id.to_string();
    conn.prepare_cached("DELETE FROM conversation_tags WHERE conversation_id = ?1")?
        .execute(params![&id_str])?;
    {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO conversation_tags (conversation_id, tag) VALUES (?1, ?2)",
        )?;
        for tag in &normalized {
            stmt.execute(params![&id_str, tag])?;
        }
    }
    let tags_json = serde_json::to_string(&normalized)?;
    conn.prepare_cached("UPDATE conversations SET tags_json = ?2 WHERE id = ?1")?
        .execute(params![&id_str, tags_json])?;
    Ok(normalized)
}

/// `insert` stores one message, with or without counting its usage.
fn save_tree_tx(
    conn: &Connection,
    tree: &ConversationTree,
    insert: impl Fn(&Connection, &Message) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    let conv = tree.conversation();
    insert_conversation_tx(conn, conv)?;
    for m in &messages {
        insert(conn, m)?;
    }
    for m in &messages {
        if let Some(parent_id) = m.parent_id {
            validate_parent_in_conversation(conn, m.conversation_id, m.id, parent_id)?;
        }
    }
    if let Some(leaf_id) = conv.active_leaf {
        validate_message_in_conversation(conn, conv.id, leaf_id)?;
    }
    insert_branch_choices_tx(conn, tree)
}

/// Whether an import with this identifier is stored already, also from a version that
/// kept the identifiers of Shale's own exports.
pub(crate) fn imported_conversation_exists_tx(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<bool> {
    let [own, imported] = id.known_forms();
    Ok(conversation_exists_tx(conn, own)? || conversation_exists_tx(conn, imported)?)
}

fn folder_context_json(conversation: &Conversation) -> StoreResult<Option<String>> {
    let context = conversation.folder_context.as_ref();
    Ok(context.map(serde_json::to_string).transpose()?)
}

pub(crate) fn insert_conversation_tx(conn: &Connection, c: &Conversation) -> StoreResult<()> {
    let model = c.model_binding.as_ref();
    let normalized_tags = normalize_tags(c.tags.iter().map(String::as_str));
    let tags_json = serde_json::to_string(&normalized_tags)?;
    let id_str = c.id.to_string();
    conn.prepare_cached(
        "INSERT INTO conversations (id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf,
                                    provider_id, provider_kind, model_id, endpoint_class,
                                    scanned_url, model_chosen, params_json, folder_context_json,
                                    archived, tags_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
    )?
    .execute(params![
        &id_str,
        c.title,
        c.folder_id.map(|f| f.to_string()),
        c.pinned,
        c.preset_id.map(|p| p.to_string()),
        to_micros(c.created_at),
        to_micros(c.updated_at),
        c.active_leaf.map(|m| m.to_string()),
        model.and_then(|m| m.provider_id).map(|p| p.to_string()),
        model.map(|m| enum_to_string(&m.provider)).transpose()?,
        model.map(|m| m.model_id.as_str()),
        model.and_then(|m| m.endpoint.as_ref()).map(enum_to_string).transpose()?,
        model.and_then(|m| m.scanned_url.as_deref()),
        model.is_some_and(|m| m.chosen_by_user),
        opt_to_json(&c.model_params)?,
        folder_context_json(c)?,
        c.archived,
        tags_json,
    ])?;
    if !normalized_tags.is_empty() {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO conversation_tags (conversation_id, tag) VALUES (?1, ?2)",
        )?;
        for tag in &normalized_tags {
            stmt.execute(params![&id_str, tag])?;
        }
    }
    Ok(())
}

/// Forgets the model and parameters of a chat, so that its preset decides again.
fn clear_selection_tx(conn: &Connection, id: ConversationId) -> StoreResult<()> {
    conn.execute(
        "UPDATE conversations
         SET provider_id = NULL, provider_kind = NULL, model_id = NULL, endpoint_class = NULL,
             scanned_url = NULL, model_chosen = 0, params_json = NULL
         WHERE id = ?1",
        params![id.to_string()],
    )?;
    Ok(())
}

/// Marker in `conversations.title_source` for a title typed by the user.
const USER_TITLE_SOURCE: &str = "user";

/// Where a conversation title came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleOrigin {
    /// Not recorded: the title was set on creation or import, or by an older version.
    Unknown,
    /// Typed by the user, so it must never be replaced automatically.
    User,
    /// Made automatically from this message and possibly the messages above it.
    Message(MessageId),
}

/// Moves a stored conversation to `newer`'s active leaf and `updated_at`, unless the
/// stored one was updated at the same time or later.
///
/// The title is kept: renaming does not change `updated_at`, so there is no way to
/// tell which title is the more recent one.
pub(crate) fn advance_conversation_tx(conn: &Connection, newer: &Conversation) -> StoreResult<()> {
    let advanced = conn
        .prepare_cached(
            "UPDATE conversations SET updated_at = ?2 WHERE id = ?1 AND updated_at < ?2",
        )?
        .execute(params![newer.id.to_string(), to_micros(newer.updated_at)])?;
    if advanced > 0 {
        move_active_leaf_tx(conn, newer.id, newer.active_leaf)?;
    }
    Ok(())
}

/// Moves the active leaf down if new messages continue the branch that ends there. Otherwise
/// they would be stored below the last visible message.
///
/// `messages` are all messages of the file with their parents, sorted by time, and `stored`
/// the ones that were here before. Those count as well, because an import that was cut off can have stored the
/// first messages below the active leaf already.
pub(crate) fn extend_active_branch_tx(
    conn: &Connection,
    id: ConversationId,
    messages: &[(Option<MessageId>, MessageId)],
    stored: &HashSet<MessageId>,
) -> StoreResult<()> {
    let stored_leaf: Option<String> = conn.query_row(
        "SELECT active_leaf FROM conversations WHERE id = ?1",
        params![id.to_string()],
        |r| r.get(0),
    )?;
    let Some(stored_leaf) = parse_opt_id("conversation active_leaf", stored_leaf)? else {
        return Ok(());
    };
    // Of several replies to the same message, the newest wins.
    let next: HashMap<MessageId, MessageId> = messages
        .iter()
        .filter_map(|&(parent, id)| Some((parent?, id)))
        .collect();
    let mut leaf = stored_leaf;
    while let Some(&child) = next.get(&leaf) {
        leaf = child;
    }
    if leaf != stored_leaf && !stored.contains(&leaf) {
        move_active_leaf_tx(conn, id, Some(leaf))?;
    }
    Ok(())
}

/// Saves every branch choice remembered by a freshly inserted `tree`.
pub(crate) fn insert_branch_choices_tx(
    conn: &Connection,
    tree: &ConversationTree,
) -> StoreResult<()> {
    let conversation_id = tree.conversation().id.to_string();
    let mut stmt = conn.prepare_cached(
        "INSERT INTO branch_choices (conversation_id, parent_id, child_id) VALUES (?1, ?2, ?3)",
    )?;
    for (parent, child) in tree.branch_choices() {
        stmt.execute(params![
            conversation_id,
            parent.to_string(),
            child.to_string()
        ])?;
    }
    Ok(())
}

/// The stored messages and branch choices of one conversation, for the rule in
/// [`shale_core::branch_choice`].
struct StoredBranchChoices<'a> {
    conn: &'a Connection,
    conversation_id: String,
}

impl StoredBranchChoices<'_> {
    fn find_id(&self, sql: &str, params: impl rusqlite::Params) -> StoreResult<Option<MessageId>> {
        let id: Option<Option<String>> = self
            .conn
            .prepare_cached(sql)?
            .query_row(params, |r| r.get(0))
            .optional()?;
        parse_opt_id("branch choice message", id.flatten())
    }
}

impl BranchChoices for StoredBranchChoices<'_> {
    type Error = StoreError;

    fn parent_of(&self, id: MessageId) -> StoreResult<Option<MessageId>> {
        self.find_id(
            "SELECT parent_id FROM messages WHERE id = ?1",
            params![id.to_string()],
        )
    }

    fn has_other_child(&self, parent: MessageId, child: MessageId) -> StoreResult<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE parent_id = ?1 AND id <> ?2)",
            )?
            .query_row(params![parent.to_string(), child.to_string()], |r| r.get(0))?)
    }

    fn newest_child(&self, parent: MessageId) -> StoreResult<Option<MessageId>> {
        self.find_id(
            "SELECT id FROM messages WHERE parent_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT 1",
            params![parent.to_string()],
        )
    }

    fn recorded_choice(&self, parent: MessageId) -> StoreResult<Option<MessageId>> {
        self.find_id(
            "SELECT child_id FROM branch_choices WHERE conversation_id = ?1 AND parent_id = ?2",
            params![self.conversation_id, parent.to_string()],
        )
    }

    fn record_choice(&mut self, parent: MessageId, child: MessageId) -> StoreResult<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO branch_choices (conversation_id, parent_id, child_id)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (conversation_id, parent_id) DO UPDATE
                     SET child_id = excluded.child_id
                     WHERE child_id <> excluded.child_id",
            )?
            .execute(params![
                self.conversation_id,
                parent.to_string(),
                child.to_string()
            ])?;
        Ok(())
    }
}

/// Stores the choice that a tree already made at the fork `parent`.
pub(super) fn record_branch_choice_tx(
    conn: &Connection,
    id: ConversationId,
    parent: MessageId,
    child: MessageId,
) -> StoreResult<()> {
    StoredBranchChoices {
        conn,
        conversation_id: id.to_string(),
    }
    .record_choice(parent, child)
}

/// Points conversation `id` at `leaf` and keeps the branch choices.
///
/// This is the only place that may update `active_leaf` of a stored conversation.
pub(crate) fn move_active_leaf_tx(
    conn: &Connection,
    id: ConversationId,
    leaf: Option<MessageId>,
) -> StoreResult<()> {
    let previous: Option<String> = conn
        .prepare_cached("SELECT active_leaf FROM conversations WHERE id = ?1")?
        .query_row(params![id.to_string()], |r| r.get(0))
        .optional()?
        .ok_or_else(|| StoreError::not_found("conversation", id))?;
    let previous = parse_opt_id("conversation active_leaf", previous)?;
    if let Some(leaf_id) = leaf {
        validate_message_in_conversation(conn, id, leaf_id)?;
    }
    let mut choices = StoredBranchChoices {
        conn,
        conversation_id: id.to_string(),
    };
    before_active_leaf_moves(&mut choices, previous, leaf)?;
    conn.prepare_cached("UPDATE conversations SET active_leaf = ?2 WHERE id = ?1")?
        .execute(params![id.to_string(), leaf.map(|m| m.to_string())])?;
    Ok(())
}

/// Keeps the branch choices of stored conversations that `messages` are about to be
/// added to. Must run before the first of them is inserted.
///
/// A conversation inserted as a whole does not need this, because
/// [`insert_branch_choices_tx`] writes its choices.
pub(crate) fn keep_branch_choices_before_insert_tx<'m>(
    conn: &Connection,
    messages: impl IntoIterator<Item = &'m Message>,
) -> StoreResult<()> {
    for message in messages {
        if let Some(parent) = message.parent_id {
            let mut choices = StoredBranchChoices {
                conn,
                conversation_id: message.conversation_id.to_string(),
            };
            before_message_is_added(&mut choices, parent)?;
        }
    }
    Ok(())
}

fn load_branch_choices(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<Vec<(MessageId, MessageId)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT parent_id, child_id FROM branch_choices WHERE conversation_id = ?1",
    )?;
    let mut rows = stmt.query(params![id.to_string()])?;
    let mut choices = Vec::new();
    while let Some(row) = rows.next()? {
        choices.push((
            parse_id("branch choice parent", &row.get::<_, String>(0)?)?,
            parse_id("branch choice child", &row.get::<_, String>(1)?)?,
        ));
    }
    Ok(choices)
}

type RawConversationSummaryRow = (
    String,
    String,
    Option<String>,
    bool,
    bool,
    String,
    Option<String>,
    i64,
    i64,
    i64,
    Option<String>,
);

fn read_conversation_summary_row(r: &Row<'_>) -> rusqlite::Result<RawConversationSummaryRow> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, Option<String>>(2)?,
        r.get::<_, bool>(3)?,
        r.get::<_, bool>(4)?,
        r.get::<_, String>(5)?,
        r.get::<_, Option<String>>(6)?,
        r.get::<_, i64>(7)?,
        r.get::<_, i64>(8)?,
        r.get::<_, i64>(9)?,
        r.get::<_, Option<String>>(10)?,
    ))
}

fn build_conversation_summary(row: RawConversationSummaryRow) -> StoreResult<ConversationSummary> {
    let (
        id,
        title,
        folder_id,
        pinned,
        archived,
        tags_json,
        preset_id,
        created,
        updated,
        count,
        preview,
    ) = row;
    let tags: Vec<String> = parse_json("conversation tags", &tags_json)?;
    Ok(ConversationSummary {
        id: parse_id("conversation id", &id)?,
        title,
        folder_id: parse_opt_id("conversation folder", folder_id)?,
        pinned,
        archived,
        tags,
        preset_id: parse_opt_id("conversation preset", preset_id)?,
        created_at: from_micros("conversation created_at", created)?,
        updated_at: from_micros("conversation updated_at", updated)?,
        message_count: usize::try_from(count).unwrap_or(0),
        preview,
    })
}

pub(crate) fn load_conversation(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<Conversation> {
    conversation_row(conn, id)?.into_conversation()
}

/// Like [`load_conversation`], but leaves out the parameters. They can then be unreadable.
pub(crate) fn load_conversation_without_params(
    conn: &Connection,
    id: ConversationId,
) -> StoreResult<Conversation> {
    let mut row = conversation_row(conn, id)?;
    row.params_json = None;
    row.into_conversation()
}

fn conversation_row(conn: &Connection, id: ConversationId) -> StoreResult<ConversationRow> {
    let sql = format!("SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE id = ?1");
    conn.query_row(&sql, params![id.to_string()], ConversationRow::read)
        .optional()?
        .ok_or_else(|| StoreError::not_found("conversation", id))
}

/// Whether the stored parameters of a chat keep it on the computer or the local network.
/// Parameters that this version cannot use can still say so. If they do not even show that,
/// the chat counts as local wherever else it can be read.
pub(crate) fn keeps_chat_local(params: &str) -> bool {
    match serde_json::from_str(params) {
        Ok(serde_json::Value::Object(params)) => params
            .get("local_only")
            .is_some_and(|mark| mark.as_bool().unwrap_or(true)),
        _ => true,
    }
}

/// Whether a chat must stay local because of its parameters or, while it has none, of its
/// preset. The built-in "Local Private" does not count: every copy of a chat keeps its ID, and
/// an older chat with it can have moved on to a hosted model.
pub(crate) fn is_local_chat_tx(conn: &Connection, id: ConversationId) -> StoreResult<bool> {
    let row = conversation_row(conn, id)?;
    if let Some(params) = row.params_json {
        return Ok(keeps_chat_local(&params));
    }
    let preset_id = parse_opt_id::<PresetId>("conversation preset", row.preset_id)?;
    let Some(preset_id) = preset_id.filter(|id| *id != LOCAL_PRIVATE_PRESET_ID) else {
        return Ok(false);
    };
    match find_preset(conn, preset_id) {
        Ok(preset) => Ok(preset.is_some_and(|preset| preset.stays_local())),
        Err(error) if is_damaged_row(&error) => Ok(true),
        Err(error) => Err(error),
    }
}

/// Sets whether a chat must stay local and nothing else. A chat without parameters gets those
/// that it would start with here. Parameters that cannot be read stay as they are.
pub(crate) fn set_local_only_tx(
    conn: &Connection,
    id: ConversationId,
    local_only: bool,
) -> StoreResult<()> {
    let conversation = match load_conversation(conn, id) {
        Ok(conversation) => conversation,
        Err(error) if is_damaged_row(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut params = match (conversation.model_params, conversation.preset_id) {
        (Some(params), _) => params,
        (None, Some(preset)) => find_preset(conn, preset)?
            .map_or_else(ModelParams::default, |preset| preset.applied_params()),
        (None, None) => ModelParams::default(),
    };
    params.local_only = local_only;
    conn.execute(
        "UPDATE conversations SET params_json = ?2 WHERE id = ?1",
        params![id.to_string(), serde_json::to_string(&params)?],
    )?;
    Ok(())
}

/// Conversations.
impl Store {
    /// Inserts a new conversation header.
    pub fn create_conversation(&self, conversation: &Conversation) -> StoreResult<()> {
        self.with_conn(|conn| insert_conversation_tx(conn, conversation))
    }

    /// Returns `true` if the conversation exists.
    pub fn conversation_exists(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_read_conn(|conn| conversation_exists_tx(conn, id))
    }

    /// Whether an exported file must say that the chat stays local, see [`is_local_chat_tx`].
    pub fn is_local_conversation(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_read_conn(|conn| is_local_chat_tx(conn, id))
    }

    /// Loads a conversation header without its messages.
    pub fn get_conversation(&self, id: ConversationId) -> StoreResult<Conversation> {
        self.with_read_conn(|conn| load_conversation(conn, id))
    }

    /// Loads the whole conversation (every branch), the branch choices remembered at its
    /// forks and its ratings, with one indexed query for each over one snapshot.
    pub fn load_tree(&self, id: ConversationId) -> StoreResult<ConversationTree> {
        self.record_load_tree_call();
        let (conversation, raw_rows, branch_choices, ratings) = self.with_read_snapshot(|conn| {
            let conversation = load_conversation(conn, id)?;
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(params![id.to_string()], MessageRow::read)?;
            let mut raw_rows = Vec::new();
            for row in rows {
                raw_rows.push(row?);
            }
            Ok((
                conversation,
                raw_rows,
                load_branch_choices(conn, id)?,
                conversation_ratings(conn, id)?,
            ))
        })?;
        let mut messages = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            messages.push(row.into_message()?);
        }
        let mut tree = ConversationTree::from_messages(conversation, messages)?;
        tree.restore_branch_choices(branch_choices);
        for (message_id, rating) in ratings {
            tree.set_rating(message_id, Some(rating));
        }
        Ok(tree)
    }

    /// Persists a complete tree (header, every message, and branch choices)
    /// atomically.
    ///
    /// For forks produced by [`ConversationTree::fork_from`], use [`Store::save_fork`].
    pub fn save_tree(&self, tree: &ConversationTree) -> StoreResult<()> {
        self.with_tx(|tx| save_tree_tx(tx, tree, insert_message_tx))
    }

    /// Like [`Self::save_tree`], for a tree whose message usage is already in
    /// the usage ledger (a promoted Quick Ask answer). The usage stays visible
    /// on the messages but is not counted again.
    ///
    /// Stores `draft` as the conversation's unsent composer text in the same transaction.
    pub fn save_tree_with_counted_usage(
        &self,
        tree: &ConversationTree,
        draft: Option<&str>,
    ) -> StoreResult<()> {
        self.with_tx(|tx| {
            save_tree_tx(tx, tree, insert_message_without_spend_tx)?;
            if let Some(draft) = draft {
                set_setting_tx(tx, &composer_draft_key(Some(tree.conversation().id)), draft)?;
            }
            Ok(())
        })
    }

    /// Persists a fork of `source` together with the knowledge folder choices of
    /// `source`, in one transaction. A fork saved without them would follow the
    /// folder defaults and could search a folder that was turned off in `source`.
    pub fn save_fork(&self, fork: &ConversationTree, source: ConversationId) -> StoreResult<()> {
        self.with_tx(|tx| {
            save_tree_tx(tx, fork, insert_message_tx)?;
            copy_conversation_knowledge_overrides_tx(tx, source, fork.conversation().id)
        })
    }

    /// Lists conversations: pinned first, then most recently updated.
    pub fn list_conversations(&self) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(None)
    }

    /// Lists non-archived conversations: pinned first, then most recently updated.
    pub fn list_active_conversations(&self) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_by_archived(false)
    }

    /// Lists archived conversations: pinned first, then most recently updated.
    pub fn list_archived_conversations(&self) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_by_archived(true)
    }

    fn list_conversations_by_archived(
        &self,
        archived: bool,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, c.title, c.folder_id, c.pinned, c.archived, c.tags_json, c.preset_id,
                        c.created_at, c.updated_at, c.message_count, c.last_preview
                 FROM conversations c
                 WHERE c.archived = ?1
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
            )?;
            let rows = stmt
                .query_map(params![archived], read_conversation_summary_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(build_conversation_summary).collect()
        })
    }

    /// Lists every tag in use along with how many conversations carry it, sorted alphabetically.
    pub fn list_tags(&self) -> StoreResult<Vec<(String, usize)>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT tag, COUNT(*) FROM conversation_tags GROUP BY tag ORDER BY tag",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let tag: String = r.get(0)?;
                    let count: i64 = r.get(1)?;
                    Ok((tag, usize::try_from(count).unwrap_or(0)))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Lists conversations carrying `tag` (normalized), ordered like [`Self::list_conversations`].
    pub fn list_conversations_by_tag(&self, tag: &str) -> StoreResult<Vec<ConversationSummary>> {
        let Some(tag) = normalize_tag(tag) else {
            return Ok(Vec::new());
        };
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT c.id, c.title, c.folder_id, c.pinned, c.archived, c.tags_json, c.preset_id,
                        c.created_at, c.updated_at, c.message_count, c.last_preview
                 FROM conversation_tags ct
                 JOIN conversations c ON c.id = ct.conversation_id
                 WHERE ct.tag = ?1
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id",
            )?;
            let rows = stmt
                .query_map(params![tag], read_conversation_summary_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(build_conversation_summary).collect()
        })
    }

    /// Lists conversations in `folder` (`None` = unfiled), same ordering.
    pub fn list_conversations_in_folder(
        &self,
        folder: Option<FolderId>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(Some(folder))
    }

    /// Loads a single conversation's sidebar summary by primary key without
    /// scanning the full conversations table.
    pub fn get_conversation_summary(&self, id: ConversationId) -> StoreResult<ConversationSummary> {
        self.with_conn(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT c.id, c.title, c.folder_id, c.pinned, c.archived, c.tags_json, c.preset_id,
                            c.created_at, c.updated_at, c.message_count, c.last_preview
                     FROM conversations c
                     WHERE c.id = ?1",
                )?
                .query_row(params![id.to_string()], read_conversation_summary_row)
                .optional()?
                .ok_or_else(|| StoreError::not_found("conversation", id))?;
            build_conversation_summary(row)
        })
    }

    fn list_conversations_where(
        &self,
        folder: Option<Option<FolderId>>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.with_read_conn(|conn| {
            let filter = match folder {
                None => "",
                Some(None) => "WHERE c.folder_id IS NULL",
                Some(Some(_)) => "WHERE c.folder_id = ?1",
            };
            let sql = format!(
                "SELECT c.id, c.title, c.folder_id, c.pinned, c.archived, c.tags_json, c.preset_id,
                        c.created_at, c.updated_at, c.message_count, c.last_preview
                 FROM conversations c {filter}
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = match folder {
                Some(Some(f)) => stmt
                    .query_map(params![f.to_string()], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                _ => stmt
                    .query_map([], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            rows.into_iter().map(build_conversation_summary).collect()
        })
    }

    /// Renames a conversation to a title typed by the user ([`TitleOrigin::User`]).
    pub fn rename_conversation(&self, id: ConversationId, title: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2, title_source = ?3 WHERE id = ?1",
                params![id.to_string(), title, USER_TITLE_SOURCE],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Sets a title generated from `source`, the deepest message whose text went into it.
    ///
    /// Returns `false` and changes nothing if `source` is no longer in the conversation, so
    /// a title that was being generated during a deletion cannot bring deleted text back.
    pub fn set_automatic_title(
        &self,
        id: ConversationId,
        title: &str,
        source: MessageId,
    ) -> StoreResult<bool> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2, title_source = ?3
                 WHERE id = ?1
                   AND EXISTS (SELECT 1 FROM messages WHERE id = ?3 AND conversation_id = ?1)",
                params![id.to_string(), title, source.to_string()],
            )?;
            Ok(n > 0)
        })
    }

    /// Returns where the current title of a conversation came from.
    pub fn conversation_title_origin(&self, id: ConversationId) -> StoreResult<TitleOrigin> {
        self.with_read_conn(|conn| {
            let source: Option<String> = conn
                .query_row(
                    "SELECT title_source FROM conversations WHERE id = ?1",
                    params![id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("conversation", id))?;
            Ok(match source.as_deref() {
                None => TitleOrigin::Unknown,
                Some(USER_TITLE_SOURCE) => TitleOrigin::User,
                Some(message) => {
                    TitleOrigin::Message(parse_id("conversation title source", message)?)
                }
            })
        })
    }

    /// Like [`Store::set_automatic_title`], but only if the title is still `expected_title`.
    ///
    /// The check and the write are one statement, so a title the user saved in the meantime
    /// cannot be overwritten.
    pub fn replace_automatic_title(
        &self,
        id: ConversationId,
        expected_title: &str,
        title: &str,
        source: MessageId,
    ) -> StoreResult<bool> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2, title_source = ?3
                 WHERE id = ?1 AND title = ?4
                   AND EXISTS (SELECT 1 FROM messages WHERE id = ?3 AND conversation_id = ?1)",
                params![id.to_string(), title, source.to_string(), expected_title],
            )?;
            Ok(n > 0)
        })
    }

    /// Pins or unpins a conversation.
    pub fn set_conversation_pinned(&self, id: ConversationId, pinned: bool) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET pinned = ?2 WHERE id = ?1",
                params![id.to_string(), pinned],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Archives or unarchives a conversation.
    pub fn set_conversation_archived(&self, id: ConversationId, archived: bool) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET archived = ?2 WHERE id = ?1",
                params![id.to_string(), archived],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Replaces a conversation's tags (normalized, deduplicated, sorted) in one transaction.
    pub fn set_conversation_tags(
        &self,
        id: ConversationId,
        tags: &[String],
    ) -> StoreResult<Vec<String>> {
        self.with_tx(|tx| set_conversation_tags_tx(tx, id, tags))
    }

    /// Adds a normalized tag to a conversation and returns its resulting tag list.
    pub fn add_conversation_tag(
        &self,
        id: ConversationId,
        raw_tag: &str,
    ) -> StoreResult<Vec<String>> {
        self.with_tx(|tx| {
            let mut tags = load_conversation(tx, id)?.tags;
            if let Some(tag) = normalize_tag(raw_tag)
                && !tags.contains(&tag)
            {
                if tags.len() >= shale_core::MAX_TAGS_PER_CONVERSATION {
                    return Err(StoreError::InvalidInput(format!(
                        "A chat can have at most {} tags.",
                        shale_core::MAX_TAGS_PER_CONVERSATION
                    )));
                }
                tags.push(tag);
            }
            set_conversation_tags_tx(tx, id, &tags)
        })
    }

    /// Removes a normalized tag from a conversation and returns its resulting tag list.
    pub fn remove_conversation_tag(
        &self,
        id: ConversationId,
        raw_tag: &str,
    ) -> StoreResult<Vec<String>> {
        self.with_tx(|tx| {
            let mut tags = load_conversation(tx, id)?.tags;
            if let Some(target) = normalize_tag(raw_tag) {
                tags.retain(|t| t != &target);
            }
            set_conversation_tags_tx(tx, id, &tags)
        })
    }

    /// Moves multiple conversations into `folder` (`None` = unfile) in one atomic transaction,
    /// updating each conversation's folder setup copy identically to
    /// [`Self::move_conversation_to_folder`]. Returns the count updated.
    pub fn bulk_move_conversations_to_folder(
        &self,
        ids: &[ConversationId],
        folder: Option<FolderId>,
    ) -> StoreResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.with_tx(|tx| {
            let folder = folder.map(|id| load_folder(tx, id)).transpose()?;
            let mut updated = 0usize;
            let mut seen = HashSet::new();
            for &id in ids {
                if !seen.insert(id) {
                    continue;
                }
                let mut conversation = match load_conversation(tx, id) {
                    Ok(c) => c,
                    Err(StoreError::NotFound { .. }) => continue,
                    Err(err) => return Err(err),
                };
                conversation.join_folder(folder.as_ref());
                let n = tx.execute(
                    "UPDATE conversations
                     SET folder_id = ?2, preset_id = ?3, folder_context_json = ?4
                     WHERE id = ?1",
                    params![
                        id.to_string(),
                        conversation.folder_id.map(|f| f.to_string()),
                        conversation.preset_id.map(|p| p.to_string()),
                        folder_context_json(&conversation)?,
                    ],
                )?;
                if conversation.model_binding.is_none() && conversation.model_params.is_none() {
                    clear_selection_tx(tx, id)?;
                }
                updated += n;
            }
            Ok(updated)
        })
    }

    /// Pins or unpins multiple conversations in one atomic transaction.
    pub fn bulk_set_conversations_pinned(
        &self,
        ids: &[ConversationId],
        pinned: bool,
    ) -> StoreResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.with_tx(|tx| {
            let mut stmt =
                tx.prepare_cached("UPDATE conversations SET pinned = ?2 WHERE id = ?1")?;
            let mut updated = 0usize;
            let mut seen = HashSet::new();
            for &id in ids {
                if seen.insert(id) {
                    updated += stmt.execute(params![id.to_string(), pinned])?;
                }
            }
            Ok(updated)
        })
    }

    /// Archives or unarchives multiple conversations in one atomic transaction.
    pub fn bulk_set_conversations_archived(
        &self,
        ids: &[ConversationId],
        archived: bool,
    ) -> StoreResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.with_tx(|tx| {
            let mut stmt =
                tx.prepare_cached("UPDATE conversations SET archived = ?2 WHERE id = ?1")?;
            let mut updated = 0usize;
            let mut seen = HashSet::new();
            for &id in ids {
                if seen.insert(id) {
                    updated += stmt.execute(params![id.to_string(), archived])?;
                }
            }
            Ok(updated)
        })
    }

    /// Permanently deletes multiple conversations (and their drafts) in one atomic transaction.
    pub fn bulk_delete_conversations(
        &self,
        ids: &[ConversationId],
    ) -> StoreResult<Vec<ConversationId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_tx(|tx| {
            let mut deleted = Vec::new();
            let mut seen = HashSet::new();
            let mut stmt = tx.prepare_cached("DELETE FROM conversations WHERE id = ?1")?;
            for &id in ids {
                if !seen.insert(id) {
                    continue;
                }
                delete_composer_draft_tx(tx, Some(id))?;
                if stmt.execute(params![id.to_string()])? > 0 {
                    deleted.push(id);
                }
            }
            Ok(deleted)
        })
    }

    /// Moves a conversation into `folder` (`None` removes it from any folder) and
    /// replaces its copy of the folder setup, see [`Conversation::join_folder`].
    pub fn move_conversation_to_folder(
        &self,
        id: ConversationId,
        folder: Option<FolderId>,
    ) -> StoreResult<()> {
        self.with_tx(|tx| {
            let folder = folder.map(|id| load_folder(tx, id)).transpose()?;
            let mut conversation = load_conversation(tx, id)?;
            conversation.join_folder(folder.as_ref());
            let n = tx.execute(
                "UPDATE conversations
                 SET folder_id = ?2, preset_id = ?3, folder_context_json = ?4
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    conversation.folder_id.map(|f| f.to_string()),
                    conversation.preset_id.map(|p| p.to_string()),
                    folder_context_json(&conversation)?,
                ],
            )?;
            if conversation.model_binding.is_none() && conversation.model_params.is_none() {
                clear_selection_tx(tx, id)?;
            }
            expect_one(n, "conversation", id)
        })
    }

    /// Lets a conversation use the folder setup it was imported with. Returns `false`, and
    /// changes nothing, if that setup or its preset is no longer what the user was `shown`.
    pub fn accept_imported_folder_setup(
        &self,
        id: ConversationId,
        shown: ImportedSetupOffer,
    ) -> StoreResult<bool> {
        self.with_tx(|tx| {
            let mut conversation = load_conversation(tx, id)?;
            let context = conversation.folder_context.as_ref();
            let preset_id = context.and_then(|context| context.preset_id);
            let preset = preset_id.map(|id| find_preset(tx, id)).transpose()?;
            if !conversation.accept_imported_setup(shown, preset.flatten().as_ref()) {
                return Ok(false);
            }
            let n = tx.execute(
                "UPDATE conversations SET preset_id = ?2, folder_context_json = ?3 WHERE id = ?1",
                params![
                    id.to_string(),
                    conversation.preset_id.map(|p| p.to_string()),
                    folder_context_json(&conversation)?,
                ],
            )?;
            if conversation.model_binding.is_none() && conversation.model_params.is_none() {
                clear_selection_tx(tx, id)?;
            }
            expect_one(n, "conversation", id)?;
            Ok(true)
        })
    }

    /// Sets the preset associated with a conversation.
    pub fn set_conversation_preset(
        &self,
        id: ConversationId,
        preset: Option<PresetId>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET preset_id = ?2 WHERE id = ?1",
                params![id.to_string(), preset.map(|p| p.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Binds a conversation to the preset, model, and parameters it continues with.
    pub fn set_conversation_selection(
        &self,
        id: ConversationId,
        preset: Option<PresetId>,
        model: &ModelBinding,
        params: &ModelParams,
    ) -> StoreResult<()> {
        let provider_kind = enum_to_string(&model.provider)?;
        let endpoint_class = model.endpoint.as_ref().map(enum_to_string).transpose()?;
        let params_json = serde_json::to_string(params)?;
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations
                 SET preset_id = ?2, provider_id = ?3, provider_kind = ?4,
                     model_id = ?5, endpoint_class = ?6, scanned_url = ?7,
                     model_chosen = ?8, params_json = ?9
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    preset.map(|p| p.to_string()),
                    model.provider_id.map(|p| p.to_string()),
                    provider_kind,
                    model.model_id,
                    endpoint_class,
                    model.scanned_url,
                    model.chosen_by_user,
                    params_json,
                ],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Records the model that a conversation continues with, and leaves its preset and parameters
    /// as they are. Default parameters would hide that an imported chat has to stay local.
    pub fn set_conversation_model(
        &self,
        id: ConversationId,
        model: &ModelBinding,
    ) -> StoreResult<()> {
        let provider_kind = enum_to_string(&model.provider)?;
        let endpoint_class = model.endpoint.as_ref().map(enum_to_string).transpose()?;
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations
                 SET provider_id = ?2, provider_kind = ?3, model_id = ?4, endpoint_class = ?5,
                     scanned_url = ?6, model_chosen = ?7
                 WHERE id = ?1",
                params![
                    id.to_string(),
                    model.provider_id.map(|p| p.to_string()),
                    provider_kind,
                    model.model_id,
                    endpoint_class,
                    model.scanned_url,
                    model.chosen_by_user,
                ],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Updates which leaf message is the active branch tip and remembers the
    /// path to it, so returning to this branch later restores the same leaf
    /// even after the tree is reloaded.
    pub fn set_active_leaf(&self, id: ConversationId, leaf: Option<MessageId>) -> StoreResult<()> {
        self.with_tx(|tx| move_active_leaf_tx(tx, id, leaf))
    }

    /// Counts the branches of a conversation, i.e. its messages without a reply, matching
    /// [`ConversationTree::branch_count`]. Returns `0` if the conversation does not exist.
    pub fn count_conversation_branches(&self, id: ConversationId) -> StoreResult<usize> {
        self.with_read_conn(|conn| {
            let count: i64 = conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM messages m
                     WHERE m.conversation_id = ?1
                       AND NOT EXISTS (SELECT 1 FROM messages child WHERE child.parent_id = m.id)",
                )?
                .query_row(params![id.to_string()], |r| r.get(0))?;
            Ok(usize::try_from(count).unwrap_or(0))
        })
    }

    /// Deletes a conversation; messages and their FTS rows cascade away. Spend
    /// stays in the usage ledger, which holds no link back to the conversation.
    /// Returns `false` if it did not exist.
    pub fn delete_conversation(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_tx(|tx| {
            delete_composer_draft_tx(tx, Some(id))?;
            Ok(tx.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }
}
