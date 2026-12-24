//! Conversation tree and branching data structures.
//!
//! Messages inside a conversation form a rooted forest/tree connected by
//! `parent_id` links. Editing or regenerating any message creates a new sibling
//! branch without destroying earlier branches; activating a known node is
//! `O(depth)` and switching by sibling offset is `O(siblings + depth)`.

use std::borrow::Cow;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::hash::{BuildHasher, Hasher};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::branch_choice::{BranchChoices, before_active_leaf_moves, before_message_is_added};
use crate::error::{CoreError, CoreResult};
use crate::events::KnowledgeCitation;
use crate::folder_setup::FolderContext;
use crate::ids::{AttachmentId, ConversationId, FolderId, MessageId, PresetId, ProviderId};
use crate::mcp::ToolCallRecord;
use crate::outside_text::{EXTERNAL_PROMPT_LABEL, TextOrigin};
use crate::provider::{ModelParams, ProviderConfig, ProviderKind, ResponseLatency, TokenUsage};
use crate::provider_choice::{EndpointClass, endpoint_class};
use crate::rating::ReplyRating;
use crate::reply_pricing::{ReplyPricing, reply_cost_usd};

/// Non-cryptographic per-map randomly-seeded hasher for 16-byte UUID keys (`MessageId`).
///
/// Avoids SipHash overhead on deep (10,000+ node) traversals while keeping `shale-core`
/// dependency-free (verified by `stress_and_opt::linear_10k_tree_traversal_subtree_map_search_and_branch_switch`).
/// This is **not** a cryptographic HashDoS-resistant hasher and is only used for
/// internally indexed `MessageId` maps.
#[derive(Clone, Debug)]
pub(crate) struct FastIdBuildHasher {
    seed: u64,
}

impl Default for FastIdBuildHasher {
    fn default() -> Self {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(0x9E37_79B9_7F4A_7C15);
        Self {
            seed: hasher.finish(),
        }
    }
}

impl BuildHasher for FastIdBuildHasher {
    type Hasher = FastIdHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIdHasher { state: self.seed }
    }
}

pub(crate) struct FastIdHasher {
    state: u64,
}

impl FastIdHasher {
    const K: u64 = 0x517C_C1B7_2722_0A95;

    #[inline]
    fn mix(&mut self, word: u64) {
        self.state = (self.state.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FastIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z ^ (z >> 27)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 16 {
            let lo = u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            let hi = u64::from_ne_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            self.mix(lo);
            self.mix(hi);
            return;
        }
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.mix(u64::from_ne_bytes(chunk));
        }
        if !rem.is_empty() {
            let mut tail = 0u64;
            for (idx, &b) in rem.iter().enumerate() {
                tail |= u64::from(b) << (idx * 8);
            }
            self.mix(tail);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

type IdMap<K, V> = HashMap<K, V, FastIdBuildHasher>;
pub(crate) type IdSet<K> = HashSet<K, FastIdBuildHasher>;

/// Author role of a message in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => f.write_str("system"),
            Self::User => f.write_str("user"),
            Self::Assistant => f.write_str("assistant"),
            Self::Tool => f.write_str("tool"),
        }
    }
}

/// Kind of attachment associated with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    TextSnippet,
}

/// [`Attachment::path`] of content that an MCP server supplied. The server's name is
/// in the attachment's name.
pub const MCP_ATTACHMENT_PATH: &str = "mcp:";

/// File, image, or text snippet attached to a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: AttachmentId,
    pub name: String,
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub size_bytes: u64,
    /// Where the content came from: the scheme and host of a web page,
    /// [`MCP_ATTACHMENT_PATH`], or a path relative to a knowledge folder.
    /// Conversations saved by older versions can
    /// still contain an absolute local path or a full URL, so use
    /// [`Attachment::redacted_path`] for anything that leaves the database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

/// Most pixels a generated image may have, in any shape. The largest size sold today, 8K,
/// is just below it.
///
/// A file of a few hundred kilobytes can declare gigabytes of pixels, so this is checked
/// against the size in the file header before anything is decoded.
pub const MAX_IMAGE_PIXELS: u64 = 8192 * 8192;

/// Counts the image attachments in `attachments`.
pub(crate) fn count_images(attachments: &[Attachment]) -> u64 {
    attachments
        .iter()
        .filter(|att| att.kind == AttachmentKind::Image)
        .count() as u64
}

impl Attachment {
    /// Returns `true` for an image whose data is stored, so that it can be sent to a model.
    ///
    /// Imported chats keep image attachments without data. No provider ever receives those.
    #[must_use]
    pub fn has_image_data(&self) -> bool {
        self.kind == AttachmentKind::Image
            && self
                .data_base64
                .as_deref()
                .is_some_and(|data| !data.trim().is_empty())
    }

    /// Returns the part of `path` that is safe to save or share.
    ///
    /// Only the scheme and host of a web URL are kept. Secret links often carry
    /// their secret in the path (`/private-<token>/basic.ics`), where it cannot
    /// be told apart from an ordinary word. Everything else is dropped, because
    /// local paths take many forms (`/home/...`, `C:\...`, `\\server\share`,
    /// `file://...`).
    #[must_use]
    pub fn redacted_path(&self) -> Option<String> {
        let path = self.path.as_deref()?;
        if path == MCP_ATTACHMENT_PATH {
            return Some(path.to_owned());
        }
        web_origin(path)
    }

    /// Where the content came from. A file that the user attached is the default.
    #[must_use]
    pub fn origin(&self) -> TextOrigin {
        match self.path.as_deref() {
            Some(MCP_ATTACHMENT_PATH) => TextOrigin::McpResource,
            Some(path) if web_origin(path).is_some() => TextOrigin::WebPage,
            _ => TextOrigin::File,
        }
    }

    /// Returns `name` without the URL path that the name of a web page contains.
    ///
    /// Names of other attachments are returned unchanged.
    #[must_use]
    pub fn redacted_name(&self) -> Cow<'_, str> {
        match self.name.split_once('/') {
            Some((host, _)) if self.origin() == TextOrigin::WebPage => {
                Cow::Owned(format!("{host}/\u{2026}"))
            }
            _ => Cow::Borrowed(&self.name),
        }
    }

    /// Whether [`Attachment::redact_source`] would leave this unchanged.
    #[must_use]
    pub fn is_source_redacted(&self) -> bool {
        self.path == self.redacted_path() && self.name == self.redacted_name()
    }

    /// Removes local paths and URL secrets from `path` and `name`.
    pub fn redact_source(&mut self) {
        // The name is recognised as a URL label by the path, so it goes first.
        self.name = self.redacted_name().into_owned();
        self.path = self.redacted_path();
    }
}

/// Returns `scheme://host[:port]` of an `http(s)` URL, or `None` for anything else.
///
/// This is the part of a web address that is safe to save, share or show in an
/// error. The user info, path, query and fragment can each hold a secret.
#[must_use]
pub fn web_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let data_summary = self
            .data_base64
            .as_ref()
            .map(|s| format!("<base64 {} bytes>", s.len()));
        f.debug_struct("Attachment")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("mime_type", &self.mime_type)
            .field("kind", &self.kind)
            .field("size_bytes", &self.size_bytes)
            .field("path", &self.path)
            .field("data_base64", &data_summary)
            .finish()
    }
}

/// Lifecycle state of a message node.
///
/// Adjacently tagged so [`MessageStatus::Error`] can be stored. An internally
/// tagged enum cannot serialize a newtype variant that contains a string
/// (`cannot serialize tagged newtype variant`). Unit variants stay
/// `{"status":"<name>"}`, which is the shape already written for pending,
/// streaming, complete, and cancelled rows, so those rows load without a
/// migration. `Error` is `{"status":"error","message":"<text>"}` and
/// `EndedEarly` is `{"status":"ended_early","message":{"reason":"<name>",...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "message", rename_all = "snake_case")]
pub enum MessageStatus {
    Pending,
    Streaming,
    Complete,
    /// Stopped by the user, or interrupted by an app exit.
    Cancelled,
    /// The provider ended the reply before the model was done. The text so far
    /// is valid but incomplete, and may be empty.
    EndedEarly(StopReason),
    Error(String),
}

/// Why a provider ended a reply before the model was done.
///
/// Tagged by name inside an object, so each reason can carry its own details
/// without changing the stored form of the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum StopReason {
    /// The reply reached the maximum number of output tokens.
    OutputLimit,
    /// The conversation filled the model's context window. A continuation would be
    /// longer still, so it cannot help.
    ContextWindow,
    /// A safety filter blocked the reply, or the model refused to go on.
    ContentFilter {
        /// The provider's own wording, such as `SAFETY` or `refusal`.
        provider_reason: String,
    },
    /// Any other reason that is not a natural end of the reply.
    Other {
        /// The provider's own wording, such as `LANGUAGE`.
        provider_reason: String,
    },
}

impl StopReason {
    /// Short sentence shown under the reply and in exports.
    #[must_use]
    pub fn notice(&self) -> Cow<'static, str> {
        match self {
            Self::OutputLimit => "Stopped: output limit reached".into(),
            Self::ContextWindow => "Stopped: the model's context window is full".into(),
            Self::ContentFilter { provider_reason } => {
                format!("Stopped by the provider's safety filter ({provider_reason})").into()
            }
            Self::Other { provider_reason } => {
                format!("Stopped early by the provider ({provider_reason})").into()
            }
        }
    }

    /// Returns `true` if asking the model for more text can finish the reply.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        match self {
            Self::OutputLimit => true,
            Self::ContextWindow | Self::ContentFilter { .. } | Self::Other { .. } => false,
        }
    }
}

impl MessageStatus {
    /// Returns `true` if the message is still actively generating.
    #[must_use]
    pub const fn is_in_progress(&self) -> bool {
        matches!(self, Self::Pending | Self::Streaming)
    }

    /// Returns `true` if **Continue** may extend a reply in this state.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        match self {
            Self::Cancelled => true,
            Self::EndedEarly(reason) => reason.can_continue(),
            Self::Pending | Self::Streaming | Self::Complete | Self::Error(_) => false,
        }
    }
}

/// Sidebar folder for organizing conversations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
    pub sort_order: i32,
    /// Text put in front of the system prompt of chats that start in this folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Preset that chats started in this folder use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_preset_id: Option<PresetId>,
}

impl Folder {
    /// Creates a new folder with the given name and sort order.
    #[must_use]
    pub fn new(name: impl Into<String>, sort_order: i32) -> Self {
        Self {
            id: FolderId::new(),
            name: name.into(),
            sort_order,
            instructions: None,
            default_preset_id: None,
        }
    }
}

/// Provider card and model that a conversation continues with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBinding {
    /// The exact card. [`ProviderId::UNRESOLVED`] means that nobody knows it and the user has to
    /// choose. `None` means the default address of a built-in kind that has no card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    /// Where the card pointed when the model was chosen for this chat. Unlike the card, it is
    /// still known after the card was removed or its address was edited. `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<EndpointClass>,
    /// Address of a scanned local server that has no card yet. The chat belongs to the card that
    /// gets this address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_url: Option<String>,
    /// `true` if the user picked this model for this chat. `false` if the chat only started with
    /// the default model, or if that is unknown.
    #[serde(default)]
    pub chosen_by_user: bool,
}

impl ModelBinding {
    /// Whether the binding names a card, which may since have been removed.
    #[must_use]
    pub fn names_a_card(&self) -> bool {
        self.provider_id
            .is_some_and(|id| id != ProviderId::UNRESOLVED)
    }

    /// Whether the chat may be sent to `card` without asking the user.
    ///
    /// A chat that ran locally, or that may have done so, stays off hosted cards until the user
    /// picks a hosted model for it. Such a pick replaces this binding before the next request.
    /// For a card that the user picked by hand, an address that the user edited later counts.
    #[must_use]
    pub fn may_continue_on(&self, card: &ProviderConfig) -> bool {
        let may_have_run_locally = match self.endpoint {
            Some(class) => class == EndpointClass::Local,
            None => !self.names_a_card() && self.provider.can_run_locally(),
        };
        !may_have_run_locally
            || card.endpoint_class() == EndpointClass::Local
            || (self.chosen_by_user && self.provider_id == Some(card.id))
    }

    /// Returns where a request would go now, or `None` if the card is unclear or gone.
    #[must_use]
    pub fn current_endpoint(&self, cards: &[ProviderConfig]) -> Option<EndpointClass> {
        if self.names_a_card() {
            return cards
                .iter()
                .find(|c| Some(c.id) == self.provider_id && c.kind == self.provider)
                .map(ProviderConfig::endpoint_class);
        }
        if self.provider_id.is_some() {
            return self.scanned_url.as_deref().map(endpoint_class);
        }
        let has_default = !cards.iter().any(|c| c.kind == self.provider)
            && !self.provider.default_base_url().is_empty();
        has_default.then(|| endpoint_class(self.provider.default_base_url()))
    }
}

/// Metadata header for a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub title: String,
    pub folder_id: Option<FolderId>,
    /// This chat's own copy of what its folder told it. It outlives the folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_context: Option<FolderContext>,
    pub pinned: bool,
    pub preset_id: Option<PresetId>,
    /// Model this conversation is bound to; `None` until one is recorded (new,
    /// imported, or pre-binding chats).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_binding: Option<ModelBinding>,
    /// Sampling parameters and system prompt this conversation is bound to.
    ///
    /// This is a snapshot rather than a reference to the preset, so later preset
    /// edits do not change how an existing conversation continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_params: Option<ModelParams>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub active_leaf: Option<MessageId>,
}

impl Conversation {
    /// Creates a new empty conversation.
    #[must_use]
    pub fn new(title: impl Into<String>) -> Self {
        let now = Utc::now();
        Self {
            id: ConversationId::new(),
            title: title.into(),
            folder_id: None,
            folder_context: None,
            pinned: false,
            preset_id: None,
            model_binding: None,
            model_params: None,
            created_at: now,
            updated_at: now,
            active_leaf: None,
        }
    }
}

/// A single message node within a [`ConversationTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub parent_id: Option<MessageId>,
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Opaque fingerprint of the provider card and endpoint that wrote
    /// [`reasoning`](Self::reasoning) and the reasoning in
    /// [`ToolCallRecord::provider_state`]. Every provider sends stored reasoning
    /// only to the same origin. `None` means unknown (older or imported
    /// messages), and such reasoning is never sent.
    ///
    /// Never part of an exported or imported file: the value could reveal the
    /// endpoint, and a file must not choose where reasoning goes. SQLite stores it
    /// in its own column.
    #[serde(skip)]
    pub reasoning_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderKind>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    /// Local Knowledge passages in the prompt of this reply, and web pages found for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<KnowledgeCitation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<ResponseLatency>,
    /// Price decided when the request was sent. `None` means that the usual price of the
    /// model applies, as for hosted providers other than OpenRouter and for replies of
    /// older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ReplyPricing>,
    pub created_at: DateTime<Utc>,
    pub status: MessageStatus,
    /// Origins of text from outside that this message was written from and that
    /// nothing else in it shows: knowledge passages and web results of the provider's
    /// own search for a reply, and everything that a summary covers. `None` for
    /// messages saved before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_origins: Option<Vec<TextOrigin>>,
}

/// Moves `content` from byte `from` to the end of `reasoning`.
///
/// A model that streams `reasoning…</think>answer` without an opening tag shows
/// only at the closing tag that its text so far was reasoning. As in a complete
/// `<think>` block, line breaks before the reasoning are dropped, and blank
/// reasoning is dropped entirely. Does nothing if `from` is not a character
/// boundary inside `content`.
pub fn move_text_to_reasoning(content: &mut String, reasoning: &mut Option<String>, from: usize) {
    if !content.is_char_boundary(from) {
        return;
    }
    // Taking the whole buffer avoids copying a long text.
    let mut moved = if from == 0 {
        std::mem::take(content)
    } else {
        let tail = content[from..].to_owned();
        content.truncate(from);
        tail
    };
    if moved.trim().is_empty() {
        return;
    }
    let line_breaks = moved.len() - moved.trim_start_matches(['\n', '\r']).len();
    moved.drain(..line_breaks);
    match reasoning {
        Some(reasoning) => reasoning.push_str(&moved),
        None => *reasoning = Some(moved),
    }
}

impl Message {
    /// Whether the message was imported or belongs to an imported chat. Copies in a
    /// fork, an export, or another import count too.
    #[must_use]
    pub fn is_imported(&self) -> bool {
        self.id.is_foreign() || self.conversation_id.is_foreign()
    }

    /// Records that this message was written from text of `origin`. Returns whether
    /// that was not known yet.
    pub fn add_outside_origin(&mut self, origin: TextOrigin) -> bool {
        let origins = self.outside_origins.get_or_insert_default();
        let is_new = !origins.contains(&origin);
        if is_new {
            origins.push(origin);
        }
        is_new
    }

    /// Creates a completed user message.
    #[must_use]
    pub fn user(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::User,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            outside_origins: None,
        }
    }

    /// Creates an assistant message (typically starting as [`MessageStatus::Pending`] or [`MessageStatus::Streaming`]).
    #[must_use]
    pub fn assistant(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        provider_id: ProviderKind,
        model_id: impl Into<String>,
        content: impl Into<String>,
        status: MessageStatus,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Assistant,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: Some(model_id.into()),
            provider_id: Some(provider_id),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status,
            outside_origins: None,
        }
    }

    /// Creates a system prompt message.
    #[must_use]
    pub fn system(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::System,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            outside_origins: None,
        }
    }

    /// Creates a tool result message.
    #[must_use]
    pub fn tool(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Tool,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            outside_origins: None,
        }
    }

    /// First non-empty line of the content, cut to `max_chars` characters.
    #[must_use]
    pub fn preview_line(&self, max_chars: usize) -> String {
        snippet_preview(&self.content, max_chars)
    }

    /// Estimates the USD cost for this message using its own recorded
    /// `provider_id`, `model_id`, `usage` and `pricing`. The usage sums every request of a
    /// tool-calling turn. Without a recorded price, the rates in effect when it was created
    /// apply.
    ///
    /// `created_at` can lie in the future: after a clock jump,
    /// [`ConversationTree::insert_new_message`] stamps messages later than the latest one
    /// in the conversation. Such a message gets today's rates, not announced later ones.
    ///
    /// Generated images are priced per image where the model is sold that way.
    /// Returns `None` when token usage, provider/model metadata, or model
    /// pricing is unavailable.
    #[must_use]
    pub fn estimated_cost_usd(&self) -> Option<f64> {
        let usage = self.usage.as_ref()?;
        let provider = self.provider_id?;
        let model_id = self.model_id.as_deref()?;
        let images = self.generated_image_count();
        let priced_at = self.created_at.min(Utc::now());
        if self.pricing.is_none() && images > 0 {
            return crate::provider::estimate_cost_with_images_at(
                provider, model_id, usage, images, priced_at,
            );
        }
        let last_tool_round = self
            .tool_calls
            .iter()
            .map(|call| call.round_index.unwrap_or(0))
            .max();
        let answered = matches!(
            self.status,
            MessageStatus::Complete | MessageStatus::EndedEarly(_)
        );
        let requests = turn_request_count(last_tool_round, answered);
        reply_cost_usd(self.pricing, provider, model_id, usage, requests, priced_at)
    }

    /// Number of images the model generated in this message.
    ///
    /// Images on user messages are vision inputs and are not counted.
    #[must_use]
    pub fn generated_image_count(&self) -> u64 {
        if self.role != Role::Assistant {
            return 0;
        }
        count_images(&self.attachments)
    }
}

/// Number of model requests whose usage is summed on an assistant message.
///
/// `last_tool_round` is the highest zero-based tool round on the message, if it called
/// tools. An answered turn, also one that the provider ended early, made one more request,
/// for the answer after the last tool results. A cancelled or failed turn did not, or
/// stopped before that request reported its usage.
#[must_use]
pub fn turn_request_count(last_tool_round: Option<u32>, answered: bool) -> u64 {
    match last_tool_round {
        Some(round) => u64::from(round) + 1 + u64::from(answered),
        None => 1,
    }
}

/// Flattened visual node describing a message in the inspector branch tree map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeNode {
    pub message_id: MessageId,
    pub parent_id: Option<MessageId>,
    pub role: Role,
    pub preview: String,
    pub depth: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub is_on_active_path: bool,
    pub is_active_leaf: bool,
    pub model_id: Option<String>,
    pub status: MessageStatus,
    pub children: Vec<MessageId>,
}

/// Topology-only row of the inspector branch map, in the same pre-order as [`SubtreeNode`].
///
/// Owns no heap data, so a map of a 10,000-message tree stays cheap to build and cache;
/// text is resolved through [`Message::preview_line`] only for the rows actually drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchMapRow {
    pub message_id: MessageId,
    pub depth: usize,
    pub sibling_index: usize,
    pub sibling_count: usize,
    pub is_on_active_path: bool,
    pub is_active_leaf: bool,
}

/// Search match result within a single message on the active conversation path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InChatMatch {
    /// Identifier of the matching message.
    pub message_id: MessageId,
    /// Zero-based index of the message along the active path.
    pub path_index: usize,
    /// Non-overlapping UTF-8 byte start offsets of each match in `message.content`.
    pub byte_offsets: Vec<usize>,
    /// Total number of non-overlapping matches in this message.
    pub match_count: usize,
}

/// In-memory indexed tree of all messages belonging to a [`Conversation`].
///
/// Supports `O(depth)` active path resolution and branch activation, `O(siblings)`
/// sibling lookup, non-destructive edit-and-branch, full conversation forking, and
/// branch map generation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationTree {
    conversation: Conversation,
    messages: IdMap<MessageId, Message>,
    children: IdMap<Option<MessageId>, Vec<MessageId>>,
    preferred_child: IdMap<MessageId, MessageId>,
    /// Kept beside the messages, not in them: see [`crate::rating`].
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    ratings: IdMap<MessageId, ReplyRating>,
}

/// Returns `proposed`, or one microsecond after `latest` if `proposed` is not later.
///
/// Compares whole microseconds because that is the precision storage keeps: two
/// timestamps that differ only below it would become a tie after a reload.
fn stamp_after(proposed: DateTime<Utc>, latest: Option<DateTime<Utc>>) -> DateTime<Utc> {
    match latest.map(|at| at.timestamp_micros()) {
        Some(latest) if proposed.timestamp_micros() <= latest => {
            DateTime::from_timestamp_micros(latest.saturating_add(1)).unwrap_or(proposed)
        }
        _ => proposed,
    }
}

impl ConversationTree {
    /// Returns the model that this chat continues with: the recorded one, or for a chat from an
    /// older version or an import the model that wrote the last answer on the active branch. A
    /// picture was one turn with another model, so the chat does not go on with that.
    #[must_use]
    pub fn bound_model(&self) -> Option<ModelBinding> {
        if let Some(binding) = &self.conversation.model_binding {
            return Some(binding.clone());
        }
        let mut cursor = self.conversation.active_leaf;
        while let Some(message) = cursor.and_then(|id| self.get(id)) {
            if message.role == Role::Assistant
                && let (Some(provider), Some(model_id)) = (message.provider_id, &message.model_id)
                && !model_id.trim().is_empty()
                && !crate::is_image_generation_model(model_id)
                && message.generated_image_count() == 0
            {
                return Some(ModelBinding {
                    provider_id: None,
                    provider,
                    model_id: model_id.clone(),
                    endpoint: None,
                    scanned_url: None,
                    chosen_by_user: false,
                });
            }
            cursor = message.parent_id;
        }
        None
    }

    /// Creates an empty tree for `conversation`.
    #[must_use]
    pub fn new(conversation: Conversation) -> Self {
        Self {
            conversation,
            messages: IdMap::default(),
            children: IdMap::default(),
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        }
    }

    /// Reconstructs a validated [`ConversationTree`] from a flat message list in
    /// `O(N + sum(k_i log k_i))` time (`O(N log N)` worst-case when sorting sibling groups).
    pub fn from_messages(conversation: Conversation, messages: Vec<Message>) -> CoreResult<Self> {
        let count = messages.len();
        let mut msg_map: IdMap<MessageId, Message> =
            HashMap::with_capacity_and_hasher(count, FastIdBuildHasher::default());
        let mut children: IdMap<Option<MessageId>, Vec<MessageId>> =
            HashMap::with_capacity_and_hasher(count.min(1) + count, FastIdBuildHasher::default());
        let mut latest: Option<(DateTime<Utc>, MessageId)> = None;

        for msg in messages {
            if msg.conversation_id != conversation.id {
                return Err(CoreError::ConversationMismatch {
                    message_id: msg.id,
                    expected: conversation.id,
                    actual: msg.conversation_id,
                });
            }
            let id = msg.id;
            let parent_id = msg.parent_id;
            let created_at = msg.created_at;

            if msg_map.insert(id, msg).is_some() {
                return Err(CoreError::InvalidBranchTarget {
                    message_id: id,
                    reason: "duplicate message id in conversation message list".into(),
                });
            }
            children
                .entry(parent_id)
                .or_insert_with(|| Vec::with_capacity(1))
                .push(id);
            if latest.is_none_or(|(ts, lid)| (created_at, id) > (ts, lid)) {
                latest = Some((created_at, id));
            }
        }

        // O(N) reachability check from all roots (`parent_id == None`). Because every
        // node has at most one parent and duplicate IDs were rejected above, all nodes
        // are reachable from roots iff every parent exists and the graph is acyclic.
        let mut visited = 0usize;
        if let Some(roots) = children.get(&None) {
            let mut stack: Vec<MessageId> = Vec::with_capacity(roots.len());
            stack.extend_from_slice(roots);
            while let Some(id) = stack.pop() {
                visited += 1;
                if let Some(kids) = children.get(&Some(id)) {
                    stack.extend_from_slice(kids);
                }
            }
        }

        if visited != msg_map.len() {
            // Distinguish missing parent references from cycles using an O(N)
            // iterative 3-state (Unvisited / Visiting / Verified) memoized walk.
            for msg in msg_map.values() {
                if let Some(parent_id) = msg.parent_id
                    && !msg_map.contains_key(&parent_id)
                {
                    return Err(CoreError::ParentNotFound(parent_id));
                }
            }

            #[derive(Clone, Copy, PartialEq, Eq)]
            enum VisitState {
                Visiting,
                Verified,
            }

            let mut visit_state: IdMap<MessageId, VisitState> =
                HashMap::with_capacity_and_hasher(msg_map.len(), FastIdBuildHasher::default());
            let mut path_buf: Vec<MessageId> = Vec::new();
            for &start_id in msg_map.keys() {
                if visit_state.get(&start_id) == Some(&VisitState::Verified) {
                    continue;
                }
                path_buf.clear();
                let mut cursor = Some(start_id);
                while let Some(id) = cursor {
                    match visit_state.get(&id) {
                        Some(VisitState::Verified) => break,
                        Some(VisitState::Visiting) => return Err(CoreError::CycleDetected(id)),
                        None => {
                            let msg = msg_map.get(&id).ok_or(CoreError::ParentNotFound(id))?;
                            visit_state.insert(id, VisitState::Visiting);
                            path_buf.push(id);
                            cursor = msg.parent_id;
                        }
                    }
                }
                for &id in &path_buf {
                    visit_state.insert(id, VisitState::Verified);
                }
            }
        }

        let mut has_branches = false;
        for sibs in children.values_mut() {
            if sibs.len() > 1 {
                has_branches = true;
                sibs.sort_by(|a, b| {
                    let ma = &msg_map[a];
                    let mb = &msg_map[b];
                    ma.created_at.cmp(&mb.created_at).then_with(|| a.cmp(b))
                });
            }
        }

        let mut conv = conversation;
        // Validate or infer active_leaf.
        if let Some(leaf) = conv.active_leaf
            && !msg_map.contains_key(&leaf)
        {
            conv.active_leaf = None;
        }
        if conv.active_leaf.is_none() {
            conv.active_leaf = latest.map(|(_, id)| id);
        }

        let mut tree = Self {
            conversation: conv,
            messages: msg_map,
            children,
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        };

        if has_branches && let Some(leaf) = tree.conversation.active_leaf {
            let Ok(()) = before_active_leaf_moves(&mut tree, None, Some(leaf));
        }

        Ok(tree)
    }

    /// Iterates over the remembered `(parent, child)` choice at every fork the user
    /// has visited, in unspecified order.
    ///
    /// [`Self::from_messages`] can only infer the choices on the active path, so
    /// persistence layers save these and hand them back to
    /// [`Self::restore_branch_choices`] after a rebuild.
    pub fn branch_choices(&self) -> impl Iterator<Item = (MessageId, MessageId)> + '_ {
        self.preferred_child
            .iter()
            .map(|(&parent, &child)| (parent, child))
    }

    /// Restores choices saved from [`Self::branch_choices`] in `O(choices)` time.
    ///
    /// Choices already known to this tree win, so the active path is never
    /// contradicted. Pairs that do not name a parent and its direct child are ignored:
    /// a stale navigation hint must not make a conversation unloadable.
    pub fn restore_branch_choices(
        &mut self,
        choices: impl IntoIterator<Item = (MessageId, MessageId)>,
    ) {
        for (parent, child) in choices {
            if self
                .messages
                .get(&child)
                .is_some_and(|m| m.parent_id == Some(parent))
            {
                self.preferred_child.entry(parent).or_insert(child);
            }
        }
    }

    /// Returns the conversation metadata header.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns a mutable reference to the conversation metadata header.
    ///
    /// Use [`Self::set_conversation`] when `active_leaf` may change, so that the
    /// branch choices are kept.
    pub fn conversation_mut(&mut self) -> &mut Conversation {
        &mut self.conversation
    }

    /// Replaces the conversation metadata header, which may move the active leaf.
    pub fn set_conversation(&mut self, conversation: Conversation) {
        self.activate(conversation.active_leaf);
        self.conversation = conversation;
    }

    /// Total number of messages across all branches in this conversation.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Returns `true` if the conversation contains no messages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Looks up a message by ID.
    #[must_use]
    pub fn get(&self, id: MessageId) -> Option<&Message> {
        self.messages.get(&id)
    }

    /// Looks up a mutable message by ID.
    pub fn get_mut(&mut self, id: MessageId) -> Option<&mut Message> {
        self.messages.get_mut(&id)
    }

    /// Returns the user's rating of message `id`, if it has one.
    #[must_use]
    pub fn rating(&self, id: MessageId) -> Option<&ReplyRating> {
        self.ratings.get(&id)
    }

    /// Sets the rating of message `id`, or takes it back with `None`. Does nothing
    /// if the tree has no such message.
    pub fn set_rating(&mut self, id: MessageId, rating: Option<ReplyRating>) {
        match rating {
            Some(rating) if self.messages.contains_key(&id) => {
                self.ratings.insert(id, rating);
            }
            _ => {
                self.ratings.remove(&id);
            }
        }
    }

    /// Iterates over all messages across all branches in arbitrary order.
    pub fn all_messages(&self) -> impl Iterator<Item = &Message> {
        self.messages.values()
    }

    /// Returns the number of branches, i.e. messages without a reply. Empty trees have none.
    #[must_use]
    pub fn branch_count(&self) -> usize {
        self.messages
            .keys()
            .filter(|id| self.children_of(Some(**id)).is_empty())
            .count()
    }

    /// Returns ordered direct children of `parent_id` (`None` for root messages).
    #[must_use]
    pub fn children_of(&self, parent_id: Option<MessageId>) -> &[MessageId] {
        self.children.get(&parent_id).map_or(&[], Vec::as_slice)
    }

    /// Inserts a message into the tree, updating sibling order, preferred path,
    /// and setting it as the conversation's `active_leaf`.
    ///
    /// `created_at` is trusted, so siblings sort the same way as in
    /// [`from_messages`](Self::from_messages). Use this for messages that already
    /// have a place in history, and [`insert_new_message`](Self::insert_new_message)
    /// for messages that are being written now.
    pub fn insert_message(&mut self, message: Message) -> CoreResult<MessageId> {
        let id = self.attach_message(message)?;
        self.activate(Some(id));
        Ok(id)
    }

    /// Inserts `messages` (parents before children) as extra branches, leaving the
    /// active leaf and the branch that every existing fork opens as they are.
    ///
    /// Stops at the first invalid message; those before it stay in the tree.
    pub fn insert_inactive_messages(&mut self, messages: Vec<Message>) -> CoreResult<()> {
        for parent in messages.iter().filter_map(|m| m.parent_id) {
            let Ok(()) = before_message_is_added(self, parent);
        }
        for message in messages {
            self.attach_message(message)?;
        }
        Ok(())
    }

    /// Validates and indexes a message without touching the active leaf or any choice.
    fn attach_message(&mut self, message: Message) -> CoreResult<MessageId> {
        if message.conversation_id != self.conversation.id {
            return Err(CoreError::ConversationMismatch {
                message_id: message.id,
                expected: self.conversation.id,
                actual: message.conversation_id,
            });
        }
        if self.messages.contains_key(&message.id) {
            return Err(CoreError::InvalidBranchTarget {
                message_id: message.id,
                reason: "duplicate message id already exists in conversation tree".into(),
            });
        }
        if let Some(parent_id) = message.parent_id {
            if parent_id == message.id {
                return Err(CoreError::CycleDetected(message.id));
            }
            if !self.messages.contains_key(&parent_id) {
                return Err(CoreError::ParentNotFound(parent_id));
            }
        }

        let id = message.id;
        let parent_id = message.parent_id;
        let created_at = message.created_at;

        self.messages.insert(id, message);
        let sibs = self
            .children
            .entry(parent_id)
            .or_insert_with(|| Vec::with_capacity(1));
        let is_ordered_append = sibs
            .last()
            .and_then(|last_id| self.messages.get(last_id))
            .is_none_or(|last_msg| (last_msg.created_at, last_msg.id) <= (created_at, id));
        if is_ordered_append {
            sibs.push(id);
        } else {
            let pos = sibs.partition_point(|sid| {
                self.messages
                    .get(sid)
                    .is_some_and(|m| (m.created_at, m.id) < (created_at, id))
            });
            sibs.insert(pos, id);
        }
        if created_at > self.conversation.updated_at {
            self.conversation.updated_at = created_at;
        }
        Ok(id)
    }

    /// Creation time for a message that is written now, as [`Self::insert_new_message`] chooses
    /// it: later than every message already in the conversation.
    #[must_use]
    pub fn next_message_time(&self) -> DateTime<Utc> {
        stamp_after(
            Utc::now(),
            self.messages.values().map(|m| m.created_at).max(),
        )
    }

    /// Inserts a message that is being written now, and returns it as stored in the tree.
    ///
    /// Sibling order and the sidebar preview both derive from `created_at`, but the
    /// system clock can move backwards (a corrected clock, dual boot, a bad NTP
    /// source). If `created_at` is not later than every message already in the
    /// conversation, it is moved to just after the latest one, so the newest message
    /// always sorts last. Callers must persist the returned message, not the one they
    /// passed in, or the order would change on reload.
    ///
    /// `updated_at` keeps the unadjusted time: it ranks this conversation against
    /// others, so an old message stamped in the future must not hold it at the top. The
    /// store knows those others and may choose a later time, which the caller takes over.
    ///
    /// Reads every message of the conversation to find the latest one: `O(N)`.
    pub fn insert_new_message(&mut self, mut message: Message) -> CoreResult<Message> {
        let written_at = message.created_at;
        let latest = self.messages.values().map(|m| m.created_at).max();
        message.created_at = stamp_after(written_at, latest);
        self.insert_message(message.clone())?;
        self.conversation.updated_at = written_at;
        Ok(message)
    }

    /// Moves timestamps later than `now` back to `now` or just before it, keeping the
    /// relative order of all messages.
    ///
    /// For imported conversations, whose timestamps come from another machine's clock.
    /// Without this, every later message would have to be stamped in the future too.
    pub fn clamp_future_timestamps(&mut self, now: DateTime<Utc>) {
        self.conversation.created_at = self.conversation.created_at.min(now);
        self.conversation.updated_at = self.conversation.updated_at.min(now);

        let mut newest_first: Vec<(DateTime<Utc>, MessageId)> = self
            .messages
            .values()
            .map(|m| (m.created_at, m.id))
            .collect();
        newest_first.sort_unstable_by(|a, b| b.cmp(a));

        let mut ceiling = now;
        for (created_at, id) in newest_first {
            // Everything after this in the list is older still.
            if created_at <= ceiling {
                break;
            }
            if let Some(message) = self.messages.get_mut(&id) {
                message.created_at = ceiling;
            }
            ceiling -= Duration::microseconds(1);
        }
    }

    /// Inserts `messages` (parents before children) as extra branches, then activates the branch
    /// through `activate`.
    ///
    /// With `activate` set to `None` the active leaf and the remembered branch at every affected
    /// parent stay as they were, unlike with [`insert_message`](Self::insert_message).
    pub fn insert_branches(
        &mut self,
        messages: Vec<Message>,
        activate: Option<MessageId>,
    ) -> CoreResult<()> {
        self.insert_inactive_messages(messages)?;
        if let Some(target) = activate {
            self.switch_to_branch(target)?;
        }
        Ok(())
    }

    /// Computes the ordered root-to-`leaf` message path in `O(depth)` time.
    ///
    /// Returns an empty vector if `leaf` does not exist in the tree.
    #[must_use]
    pub fn active_path(&self, leaf: MessageId) -> Vec<&Message> {
        if !self.messages.contains_key(&leaf) {
            return Vec::new();
        }
        let total = self.messages.len();
        // Estimate depth without over-allocating on wide bushy trees while avoiding
        // repeated reallocations on deep linear chains.
        let initial_cap = if self.children.len() >= total.saturating_mul(3) / 4 {
            total
        } else {
            total.min(64)
        };
        let mut path = Vec::with_capacity(initial_cap);
        let mut cursor = Some(leaf);
        while let Some(id) = cursor {
            if path.len() >= total {
                break;
            }
            let Some(msg) = self.messages.get(&id) else {
                break;
            };
            path.push(msg);
            cursor = msg.parent_id;
        }
        path.reverse();
        path
    }

    /// Convenience helper returning [`active_path`](Self::active_path) for the
    /// conversation's current `active_leaf`.
    #[must_use]
    pub fn current_active_path(&self) -> Vec<&Message> {
        self.conversation
            .active_leaf
            .map(|leaf| self.active_path(leaf))
            .unwrap_or_default()
    }

    /// Zero-allocation sibling lookup returning `(zero_based_index, total_siblings, ordered_slice)`.
    ///
    /// Returns `(0, 0, &[])` if `msg_id` is not present in the tree.
    #[must_use]
    pub fn sibling_slice(&self, msg_id: MessageId) -> (usize, usize, &[MessageId]) {
        let Some(msg) = self.messages.get(&msg_id) else {
            return (0, 0, &[]);
        };
        let Some(list) = self.children.get(&msg.parent_id) else {
            return (0, 0, &[]);
        };
        let idx = list.iter().position(|&id| id == msg_id).unwrap_or(0);
        (idx, list.len(), list.as_slice())
    }

    /// Returns `(zero_based_index, total_siblings, ordered_sibling_ids)` for `msg_id`.
    ///
    /// Used by branch navigation controls (e.g. `< 2/3 >` renders `index + 1` of `total`).
    /// Returns `(0, 0, Vec::new())` if `msg_id` is not present in the tree.
    #[must_use]
    pub fn siblings(&self, msg_id: MessageId) -> (usize, usize, Vec<MessageId>) {
        let (idx, total, slice) = self.sibling_slice(msg_id);
        let mut owned = Vec::with_capacity(slice.len());
        owned.extend_from_slice(slice);
        (idx, total, owned)
    }

    /// Non-destructively edits `target_id` by creating a new sibling branch sharing
    /// the same parent and role, making the new message the active leaf. `O(N)`, like
    /// [`insert_new_message`](Self::insert_new_message).
    ///
    /// The new text is usually a changed copy of the old one, so the marks of text from
    /// outside stay, also if the edit removes the label of an MCP prompt.
    pub fn edit_and_branch(
        &mut self,
        target_id: MessageId,
        new_content: String,
        attachments: Vec<Attachment>,
    ) -> CoreResult<MessageId> {
        let target = self
            .messages
            .get(&target_id)
            .ok_or(CoreError::MessageNotFound(target_id))?;

        let mut branched = Message {
            id: if target.is_imported() {
                MessageId::new_foreign()
            } else {
                MessageId::new()
            },
            conversation_id: self.conversation.id,
            parent_id: target.parent_id,
            role: target.role,
            content: new_content,
            reasoning: None,
            reasoning_origin: None,
            model_id: target.model_id.clone(),
            provider_id: target.provider_id,
            attachments,
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            outside_origins: target.outside_origins.clone(),
        };
        if target.content.contains(EXTERNAL_PROMPT_LABEL) {
            branched.add_outside_origin(TextOrigin::McpPrompt);
        }

        Ok(self.insert_new_message(branched)?.id)
    }

    /// Forks a brand-new independent [`ConversationTree`] containing a clean copy of
    /// the path from the root down to and including `pivot_id`.
    ///
    /// Cloned messages have their `usage` and `latency` cleared because those metrics
    /// belong to the original conversation's API calls and must not be double-counted
    /// in cost analytics. Ratings are not copied either, so that each one counts once.
    ///
    /// The copy of an imported chat or message still counts as imported.
    pub fn fork_from(&self, pivot_id: MessageId, new_title: impl Into<String>) -> CoreResult<Self> {
        if !self.messages.contains_key(&pivot_id) {
            return Err(CoreError::MessageNotFound(pivot_id));
        }

        let mut forked_conv = Conversation::new(new_title);
        if self.conversation.id.is_foreign() {
            forked_conv.id = forked_conv.id.to_foreign();
        }
        forked_conv.folder_id = self.conversation.folder_id;
        forked_conv
            .folder_context
            .clone_from(&self.conversation.folder_context);
        forked_conv.preset_id = self.conversation.preset_id;
        forked_conv
            .model_binding
            .clone_from(&self.conversation.model_binding);
        forked_conv
            .model_params
            .clone_from(&self.conversation.model_params);

        let path = self.active_path(pivot_id);
        let cap = path.len();
        let mut forked = Self {
            conversation: forked_conv,
            messages: HashMap::with_capacity_and_hasher(cap, FastIdBuildHasher::default()),
            children: HashMap::with_capacity_and_hasher(
                cap.saturating_add(1),
                FastIdBuildHasher::default(),
            ),
            preferred_child: IdMap::default(),
            ratings: IdMap::default(),
        };

        let forked_at = forked.conversation.updated_at;
        let mut new_parent: Option<MessageId> = None;
        let mut latest: Option<DateTime<Utc>> = None;
        for orig in path {
            let mut cloned = orig.clone();
            cloned.id = if orig.is_imported() {
                MessageId::new_foreign()
            } else {
                MessageId::new()
            };
            cloned.conversation_id = forked.conversation.id;
            cloned.parent_id = new_parent;
            cloned.usage = None;
            cloned.latency = None;
            // The source path may contain a clock jump; keep the copy in path order so
            // that its preview shows the last message.
            cloned.created_at = stamp_after(cloned.created_at, latest);
            latest = Some(cloned.created_at);
            let inserted_id = forked.insert_message(cloned)?;
            new_parent = Some(inserted_id);
        }
        forked.conversation.updated_at = forked_at;

        Ok(forked)
    }

    /// Switches from `msg_id` to a sibling offset by `delta` (e.g. `-1` for previous,
    /// `+1` for next) in `O(siblings + depth)` time, scanning `msg_id`'s sibling group
    /// and descending along preferred descendants to update `active_leaf`.
    pub fn switch_sibling(&mut self, msg_id: MessageId, delta: isize) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&msg_id) {
            return Err(CoreError::MessageNotFound(msg_id));
        }
        let target_id = {
            let (idx, total, sibs) = self.sibling_slice(msg_id);
            if total == 0 {
                return Err(CoreError::InvalidBranchTarget {
                    message_id: msg_id,
                    reason: "message has no sibling list".into(),
                });
            }
            let target_idx = idx
                .checked_add_signed(delta)
                .filter(|&target| target < total)
                .ok_or_else(|| CoreError::InvalidBranchTarget {
                    message_id: msg_id,
                    reason: format!(
                        "sibling offset {delta} from index {idx} out of bounds for {total} siblings"
                    ),
                })?;
            sibs[target_idx]
        };
        self.switch_to_branch(target_id)
    }

    /// Activates the branch passing through `node_id` in `O(depth)` time, updating
    /// ancestor branch preferences and descending to the preferred leaf below `node_id`.
    pub fn switch_to_branch(&mut self, node_id: MessageId) -> CoreResult<MessageId> {
        if !self.messages.contains_key(&node_id) {
            return Err(CoreError::MessageNotFound(node_id));
        }

        // Remember this branch on every ancestor up to root, and the branch being left
        // before the descent below looks up the choices.
        self.activate(Some(node_id));

        // Descend through preferred children (or latest child) until reaching a leaf.
        let mut cursor = node_id;
        let limit = self.messages.len();
        for _ in 0..=limit {
            let Some(kids) = self.children.get(&Some(cursor)) else {
                break;
            };
            let next = if kids.len() == 1 {
                Some(kids[0])
            } else {
                self.preferred_child
                    .get(&cursor)
                    .copied()
                    .filter(|cid| self.messages.contains_key(cid))
                    .or_else(|| kids.last().copied())
            };
            match next {
                Some(child) => cursor = child,
                None => break,
            }
        }

        self.activate(Some(cursor));
        Ok(cursor)
    }

    /// Returns `node_id` followed by every descendant across all branches below it.
    ///
    /// Returns an empty vector if `node_id` does not exist in the tree. Uses an explicit
    /// work list (zero recursion), so arbitrarily deep threads cannot overflow the stack.
    #[must_use]
    pub fn subtree_ids(&self, node_id: MessageId) -> Vec<MessageId> {
        if !self.messages.contains_key(&node_id) {
            return Vec::new();
        }
        let mut ids = vec![node_id];
        let mut next = 0;
        while let Some(&id) = ids.get(next) {
            ids.extend_from_slice(self.children_of(Some(id)));
            next += 1;
        }
        ids
    }

    /// Permanently removes `node_id` and every message below it, returning the removed IDs
    /// (`node_id` first).
    ///
    /// Remaining siblings close the gap, so their indices and counts are renumbered. When the
    /// active leaf was inside the removed subtree, the nearest sibling branch (previous, else
    /// next) becomes active down to its preferred leaf; without siblings the parent becomes the
    /// leaf, and removing the only root leaves an empty conversation. An active leaf outside the
    /// subtree is untouched.
    pub fn remove_subtree(&mut self, node_id: MessageId) -> CoreResult<Vec<MessageId>> {
        let parent_id = self
            .messages
            .get(&node_id)
            .ok_or(CoreError::MessageNotFound(node_id))?
            .parent_id;

        let removed = self.subtree_ids(node_id);
        let mut active_leaf_removed = false;
        for &id in &removed {
            self.messages.remove(&id);
            self.children.remove(&Some(id));
            self.preferred_child.remove(&id);
            self.ratings.remove(&id);
            active_leaf_removed |= self.conversation.active_leaf == Some(id);
        }

        let mut fallback_sibling = None;
        let mut siblings_left = 0;
        if let Some(siblings) = self.children.get_mut(&parent_id) {
            if let Some(index) = siblings.iter().position(|&id| id == node_id) {
                siblings.remove(index);
                fallback_sibling = siblings.get(index.saturating_sub(1)).copied();
            }
            siblings_left = siblings.len();
        }
        if siblings_left == 0 {
            // Childless nodes have no `children` entry anywhere else in the tree.
            self.children.remove(&parent_id);
        }

        // An inactive parent may still remember the removed branch as its last visited child.
        if let Some(parent) = parent_id
            && self.preferred_child.get(&parent) == Some(&node_id)
        {
            match fallback_sibling {
                Some(sibling) if siblings_left > 1 => {
                    self.preferred_child.insert(parent, sibling);
                }
                _ => {
                    self.preferred_child.remove(&parent);
                }
            }
        }

        if active_leaf_removed {
            self.conversation.active_leaf = None;
            if let Some(next) = fallback_sibling.or(parent_id) {
                self.switch_to_branch(next)?;
            }
        }
        Ok(removed)
    }

    /// Walks the whole tree in pre-order and returns one topology-only row per message.
    ///
    /// Uses an explicit heap-allocated stack (zero recursion), so trees of arbitrary
    /// depth (10,000+ messages) are traversed safely without risking call-stack overflow.
    #[must_use]
    pub fn branch_map_rows(&self) -> Vec<BranchMapRow> {
        let total = self.messages.len();
        if total == 0 {
            return Vec::new();
        }

        let active_leaf = self.conversation.active_leaf;
        let mut active_set: IdSet<MessageId> = IdSet::default();
        if let Some(leaf) = active_leaf {
            let mut cursor = Some(leaf);
            while let Some(id) = cursor {
                if active_set.len() >= total || !active_set.insert(id) {
                    break;
                }
                cursor = self.messages.get(&id).and_then(|m| m.parent_id);
            }
        }

        struct Frame {
            message_id: MessageId,
            depth: usize,
            sibling_index: usize,
            sibling_count: usize,
        }

        let roots = self.children_of(None);
        let mut stack: Vec<Frame> = Vec::with_capacity(roots.len().max(16));
        let root_count = roots.len();
        for (sibling_index, &message_id) in roots.iter().enumerate().rev() {
            stack.push(Frame {
                message_id,
                depth: 0,
                sibling_index,
                sibling_count: root_count,
            });
        }

        let mut out = Vec::with_capacity(total);
        while let Some(frame) = stack.pop() {
            if out.len() >= total {
                break;
            }
            if !self.messages.contains_key(&frame.message_id) {
                continue;
            }
            let kids = self.children_of(Some(frame.message_id));
            let kid_count = kids.len();
            if kid_count > 0 {
                let next_depth = frame.depth.saturating_add(1);
                for (sibling_index, &child_id) in kids.iter().enumerate().rev() {
                    stack.push(Frame {
                        message_id: child_id,
                        depth: next_depth,
                        sibling_index,
                        sibling_count: kid_count,
                    });
                }
            }
            out.push(BranchMapRow {
                message_id: frame.message_id,
                depth: frame.depth,
                sibling_index: frame.sibling_index,
                sibling_count: frame.sibling_count,
                is_on_active_path: active_set.contains(&frame.message_id),
                is_active_leaf: active_leaf == Some(frame.message_id),
            });
        }
        out
    }

    /// Generates a pre-order flattened branch tree map with message previews and metadata.
    ///
    /// Same rows and order as [`Self::branch_map_rows`], with owned text per message.
    #[must_use]
    pub fn subtree_map(&self) -> Vec<SubtreeNode> {
        self.branch_map_rows()
            .into_iter()
            .filter_map(|row| {
                let msg = self.messages.get(&row.message_id)?;
                Some(SubtreeNode {
                    message_id: row.message_id,
                    parent_id: msg.parent_id,
                    role: msg.role,
                    preview: msg.preview_line(64),
                    depth: row.depth,
                    sibling_index: row.sibling_index,
                    sibling_count: row.sibling_count,
                    is_on_active_path: row.is_on_active_path,
                    is_active_leaf: row.is_active_leaf,
                    model_id: msg.model_id.clone(),
                    status: msg.status.clone(),
                    children: self.children_of(Some(row.message_id)).to_vec(),
                })
            })
            .collect()
    }

    /// Searches all messages on the current active path for case-insensitive occurrences
    /// of `query`, returning ordered [`InChatMatch`] entries with non-overlapping UTF-8
    /// byte offsets.
    ///
    /// Performs zero per-message heap allocations during matching (using a stack-allocated
    /// case-insensitive Boyer-Moore-Horspool matcher when `query` is pure ASCII and a
    /// streaming `char::to_lowercase` matcher for non-ASCII Unicode queries).
    #[must_use]
    pub fn find_in_active_path(&self, query: &str) -> Vec<InChatMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let Some(active_leaf) = self.conversation.active_leaf else {
            return Vec::new();
        };
        let total = self.messages.len();
        if total == 0 || !self.messages.contains_key(&active_leaf) {
            return Vec::new();
        }

        let mut results = Vec::new();
        let mut path_len = 0usize;

        if query.is_ascii() {
            let mut stack_buf = [0u8; 128];
            let heap_buf: Vec<u8>;
            let needle_lower: &[u8] = if query.len() <= stack_buf.len() {
                for (dst, &src) in stack_buf.iter_mut().zip(query.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                &stack_buf[..query.len()]
            } else {
                heap_buf = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
                &heap_buf
            };

            let matcher = AsciiCaseInsensitiveMatcher::new(needle_lower);
            let mut cursor = Some(active_leaf);
            while let Some(id) = cursor {
                if path_len >= total {
                    break;
                }
                let Some(msg) = self.messages.get(&id) else {
                    break;
                };
                let offsets = matcher.find_all(&msg.content);
                if !offsets.is_empty() {
                    let match_count = offsets.len();
                    results.push(InChatMatch {
                        message_id: msg.id,
                        path_index: path_len,
                        byte_offsets: offsets,
                        match_count,
                    });
                }
                path_len += 1;
                cursor = msg.parent_id;
            }
        } else {
            let needle_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
            if needle_lower.is_empty() {
                return Vec::new();
            }
            let mut cursor = Some(active_leaf);
            while let Some(id) = cursor {
                if path_len >= total {
                    break;
                }
                let Some(msg) = self.messages.get(&id) else {
                    break;
                };
                let offsets = find_unicode_case_insensitive_offsets(&msg.content, &needle_lower);
                if !offsets.is_empty() {
                    let match_count = offsets.len();
                    results.push(InChatMatch {
                        message_id: msg.id,
                        path_index: path_len,
                        byte_offsets: offsets,
                        match_count,
                    });
                }
                path_len += 1;
                cursor = msg.parent_id;
            }
        }

        // Convert leaf-to-root order and indices back into root-to-leaf order.
        results.reverse();
        let last_idx = path_len.saturating_sub(1);
        for hit in &mut results {
            hit.path_index = last_idx.saturating_sub(hit.path_index);
        }

        results
    }

    /// Aggregates token usage and per-turn estimated USD cost across the
    /// currently active branch in a single zero-allocation traversal.
    ///
    /// Each message on the active path is priced using its own recorded
    /// `provider_id` and `model_id` via [`Message::estimated_cost_usd`], so
    /// switching the composer's selected model never changes historical
    /// session cost. Messages without usage, provider/model metadata, or known
    /// pricing contribute `0.0` to the summed cost while still contributing
    /// any recorded tokens to the usage total.
    #[must_use]
    pub fn active_path_usage_and_cost(&self) -> (TokenUsage, f64) {
        let Some(active_leaf) = self.conversation.active_leaf else {
            return (TokenUsage::default(), 0.0);
        };
        let total = self.messages.len();
        if total == 0 {
            return (TokenUsage::default(), 0.0);
        }

        let mut usage = TokenUsage::default();
        let mut cost_usd = 0.0;
        let mut visited = 0usize;
        let mut cursor = Some(active_leaf);
        while let Some(id) = cursor {
            if visited >= total {
                break;
            }
            let Some(msg) = self.messages.get(&id) else {
                break;
            };
            if let Some(msg_usage) = msg.usage {
                usage += msg_usage;
            }
            if let Some(cost) = msg.estimated_cost_usd()
                && cost.is_finite()
                && cost >= 0.0
            {
                cost_usd += cost;
            }
            visited += 1;
            cursor = msg.parent_id;
        }
        (usage, cost_usd)
    }

    /// Counts the replies on the active branch whose cost is unknown and therefore missing
    /// from [`Self::active_path_usage_and_cost`].
    #[must_use]
    pub fn active_path_unknown_costs(&self) -> usize {
        self.current_active_path()
            .iter()
            .filter(|msg| msg.usage.is_some() && msg.estimated_cost_usd().is_none())
            .count()
    }

    /// Aggregates token usage across the currently active branch.
    #[must_use]
    pub fn active_path_usage(&self) -> TokenUsage {
        self.active_path_usage_and_cost().0
    }

    /// Aggregates per-turn estimated USD cost across the currently active branch.
    #[must_use]
    pub fn active_path_cost_usd(&self) -> f64 {
        self.active_path_usage_and_cost().1
    }

    /// Aggregates token usage across all messages in all branches of this conversation.
    #[must_use]
    pub fn total_usage(&self) -> TokenUsage {
        self.messages
            .values()
            .filter_map(|m| m.usage)
            .fold(TokenUsage::default(), |acc, u| acc + u)
    }

    /// Every change of the active leaf goes through here, or through
    /// [`Self::set_conversation`], so that no branch choice is forgotten.
    fn activate(&mut self, leaf: Option<MessageId>) {
        let previous = self.conversation.active_leaf;
        let Ok(()) = before_active_leaf_moves(self, previous, leaf);
        self.conversation.active_leaf = leaf;
    }
}

/// Lookups in a tree cannot fail.
impl BranchChoices for ConversationTree {
    type Error = Infallible;

    fn parent_of(&self, id: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.messages.get(&id).and_then(|m| m.parent_id))
    }

    fn has_other_child(&self, parent: MessageId, child: MessageId) -> Result<bool, Infallible> {
        Ok(self.children_of(Some(parent)).iter().any(|&id| id != child))
    }

    fn newest_child(&self, parent: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.children_of(Some(parent)).last().copied())
    }

    fn recorded_choice(&self, parent: MessageId) -> Result<Option<MessageId>, Infallible> {
        Ok(self.preferred_child.get(&parent).copied())
    }

    fn record_choice(&mut self, parent: MessageId, child: MessageId) -> Result<(), Infallible> {
        self.preferred_child.insert(parent, child);
        Ok(())
    }
}

/// Stack-allocated ASCII case-insensitive Boyer-Moore-Horspool matcher.
struct AsciiCaseInsensitiveMatcher<'a> {
    needle_lower: &'a [u8],
    last_lo: u8,
    last_hi: u8,
    skip: [usize; 256],
}

impl<'a> AsciiCaseInsensitiveMatcher<'a> {
    fn new(needle_lower: &'a [u8]) -> Self {
        let nlen = needle_lower.len();
        let mut skip = [nlen; 256];
        if nlen > 1 {
            let last_idx = nlen - 1;
            for (idx, &b) in needle_lower[..last_idx].iter().enumerate() {
                let shift = last_idx - idx;
                skip[b as usize] = shift;
                skip[b.to_ascii_uppercase() as usize] = shift;
            }
        }
        let last_lo = needle_lower.last().copied().unwrap_or(0);
        let last_hi = last_lo.to_ascii_uppercase();
        Self {
            needle_lower,
            last_lo,
            last_hi,
            skip,
        }
    }

    fn find_all(&self, haystack: &str) -> Vec<usize> {
        let nlen = self.needle_lower.len();
        let hbytes = haystack.as_bytes();
        if nlen == 0 || hbytes.len() < nlen {
            return Vec::new();
        }

        let mut offsets = Vec::new();
        if nlen == 1 {
            let lo = self.last_lo;
            let hi = self.last_hi;
            let mut idx = 0;
            while idx < hbytes.len() {
                let b = hbytes[idx];
                if b == lo || b == hi {
                    offsets.push(idx);
                }
                idx += 1;
            }
            return offsets;
        }

        let last_idx = nlen - 1;
        let last_start = hbytes.len() - nlen;
        let mut i = 0usize;

        while i <= last_start {
            let last_byte = hbytes[i + last_idx];
            if (last_byte == self.last_lo || last_byte == self.last_hi)
                && hbytes[i..i + last_idx].eq_ignore_ascii_case(&self.needle_lower[..last_idx])
            {
                offsets.push(i);
                i += nlen;
            } else {
                i += self.skip[last_byte as usize];
            }
        }

        offsets
    }
}

fn find_unicode_case_insensitive_offsets(haystack: &str, needle_lower: &[char]) -> Vec<usize> {
    if needle_lower.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let first_needle = needle_lower[0];
    let mut offsets = Vec::new();
    let mut skip_until = 0usize;

    for (start_byte, ch) in haystack.char_indices() {
        if start_byte < skip_until {
            continue;
        }
        let mut lower_iter = ch.to_lowercase();
        if lower_iter.next() != Some(first_needle) {
            continue;
        }
        if let Some(matched_bytes) = match_unicode_at(&haystack[start_byte..], needle_lower) {
            offsets.push(start_byte);
            skip_until = start_byte + matched_bytes;
        }
    }

    offsets
}

fn match_unicode_at(haystack_tail: &str, needle_lower: &[char]) -> Option<usize> {
    let mut needle_idx = 0usize;
    for (byte_offset, ch) in haystack_tail.char_indices() {
        for lc in ch.to_lowercase() {
            if needle_idx >= needle_lower.len() || lc != needle_lower[needle_idx] {
                return None;
            }
            needle_idx += 1;
        }
        if needle_idx == needle_lower.len() {
            return Some(byte_offset + ch.len_utf8());
        }
    }
    None
}

fn snippet_preview(content: &str, max_chars: usize) -> String {
    let first_line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}
