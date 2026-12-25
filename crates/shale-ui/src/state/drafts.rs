//! The composer draft: its attachments, Edit & Branch and texts that come back.

use shale_core::{Attachment, AttachmentId, Message, MessageId, UnsentDraft};

use super::ShaleUiState;
use super::mcp::PendingMcpRequest;
use super::types::{ModelSelection, PendingSend};

/// What to add at the end of `draft` so that `text` follows as its own paragraph.
pub(crate) fn text_below_draft(draft: &str, text: &str) -> String {
    let separator = if draft.is_empty() || draft.ends_with("\n\n") {
        ""
    } else if draft.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{separator}{text}")
}

/// Unsent composer contents set aside while Edit & Branch borrows the shared composer.
#[derive(Debug, Clone, Default)]
pub(super) struct ComposerDraft {
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
    /// See [`ShaleUiState::composer_draft_model`].
    model: Option<ModelSelection>,
    /// `@url` pages still loading for this draft; see [`ShaleUiState::pending_url_fetches`].
    pub(super) pending_url_fetches: Vec<String>,
    /// MCP requests made for this draft whose replies have not arrived yet.
    pub(super) pending_mcp_requests: Vec<PendingMcpRequest>,
    /// Images still being converted; see [`ShaleUiState::pending_image_conversions`].
    pub(super) pending_image_conversions: Vec<AttachmentId>,
}

impl ShaleUiState {
    /// Text that the composer shows when `message` is edited.
    ///
    /// `/image a red kite` is stored as `a red kite`. The command is put back here, so
    /// that the edit goes to an image model again and the user can see that it will.
    #[must_use]
    pub fn composer_text_for_edit(&self, message: &Message) -> String {
        if self.image_model_behind_reply(message.id).is_some() {
            format!("/image {}", message.content)
        } else {
            message.content.clone()
        }
    }

    /// Removes and returns the failed first message queued under `request_id`.
    pub fn take_failed_send(&mut self, request_id: u64) -> Option<PendingSend> {
        let index = self
            .failed_sends
            .iter()
            .position(|failed| failed.request_id == request_id)?;
        Some(self.failed_sends.remove(index))
    }

    /// Enters Edit & Branch mode for `target_id`, staging its attachments and setting the
    /// unsent draft (`current_text` plus the staged attachments) aside.
    ///
    /// Returns the text to load into the composer, or `None` when the active conversation has
    /// no such message. Switching targets while already editing keeps the original draft
    /// stashed, because the composer then holds edit text rather than a draft.
    #[must_use]
    pub fn begin_message_edit(
        &mut self,
        target_id: MessageId,
        current_text: &str,
    ) -> Option<String> {
        let target = self.active_tree.as_ref()?.get(target_id)?;
        let content = self.composer_text_for_edit(target);
        let target_attachments = target.attachments.clone();
        let previous_attachments =
            std::mem::replace(&mut self.composer_attachments, target_attachments);
        let previous_url_fetches = std::mem::take(&mut self.pending_url_fetches);
        let previous_image_conversions = std::mem::take(&mut self.pending_image_conversions);
        let previous_mcp_requests = std::mem::take(&mut self.pending_mcp_requests);
        // The edit itself uses the window's model.
        let previous_model = self.composer_draft_model.take();
        if self.editing_message_id.replace(target_id).is_none() {
            self.stashed_composer_draft = Some(ComposerDraft {
                text: current_text.to_owned(),
                attachments: previous_attachments,
                model: previous_model,
                pending_url_fetches: previous_url_fetches,
                pending_mcp_requests: previous_mcp_requests,
                pending_image_conversions: previous_image_conversions,
            });
        }
        self.reset_composer_transients();
        Some(content)
    }

    /// Leaves Edit & Branch mode and puts the stashed attachments back in the composer.
    ///
    /// Pages and MCP replies still loading and images still converting for the edit are forgotten,
    /// so they cannot land in the draft later.
    ///
    /// Returns the stashed text to load into the composer, or `None` when no edit was active.
    #[must_use]
    pub fn end_message_edit(&mut self) -> Option<String> {
        self.editing_message_id.take()?;
        let draft = self.stashed_composer_draft.take().unwrap_or_default();
        self.composer_attachments = draft.attachments;
        self.pending_url_fetches = draft.pending_url_fetches;
        self.pending_image_conversions = draft.pending_image_conversions;
        self.pending_mcp_requests = draft.pending_mcp_requests;
        self.composer_draft_model = draft.model;
        self.reset_composer_transients();
        Some(draft.text)
    }

    /// Marks the conversion of pasted image `id` as finished and returns the attachments of the
    /// draft it was pasted into, which Edit & Branch may have set aside in the meantime.
    ///
    /// Returns `None` when the window no longer holds that draft: the chat has changed, or it
    /// was an edit that has since been cancelled or replaced by another one.
    pub(crate) fn finish_image_conversion(
        &mut self,
        id: AttachmentId,
    ) -> Option<&mut Vec<Attachment>> {
        let current = (
            &mut self.pending_image_conversions,
            &mut self.composer_attachments,
        );
        let stashed = self
            .stashed_composer_draft
            .as_mut()
            .map(|draft| (&mut draft.pending_image_conversions, &mut draft.attachments));
        for (pending, attachments) in stashed.into_iter().chain([current]) {
            if let Some(index) = pending.iter().position(|pending_id| *pending_id == id) {
                pending.remove(index);
                return Some(attachments);
            }
        }
        None
    }

    /// The draft that Edit & Branch mode has set aside, as text and attachments. `None` when no
    /// edit is active, so the composer itself holds the draft.
    pub(crate) fn stashed_draft(&self) -> Option<(&str, &[Attachment])> {
        self.stashed_composer_draft
            .as_ref()
            .map(|draft| (draft.text.as_str(), &draft.attachments[..]))
    }

    /// The files of the unsent draft, which Edit & Branch mode may have set aside.
    pub(crate) fn draft_attachments_mut(&mut self) -> &mut Vec<Attachment> {
        match &mut self.stashed_composer_draft {
            Some(draft) => &mut draft.attachments,
            None => &mut self.composer_attachments,
        }
    }

    /// `@url` pages still loading for the unsent draft, not for an edit.
    pub(crate) fn draft_url_fetches(&self) -> &[String] {
        self.stashed_composer_draft
            .as_ref()
            .map_or(&self.pending_url_fetches, |draft| {
                &draft.pending_url_fetches
            })
    }

    /// Adds an older `draft` above the one that Edit & Branch mode has set aside. Returns `false`
    /// when no edit is active.
    pub(crate) fn put_before_stashed_draft(&mut self, draft: &UnsentDraft) -> bool {
        let Some(stashed) = self.stashed_composer_draft.as_mut() else {
            return false;
        };
        let joined = draft.clone().followed_by(UnsentDraft {
            text: std::mem::take(&mut stashed.text),
            attachments: std::mem::take(&mut stashed.attachments),
        });
        stashed.text = joined.text;
        stashed.attachments = joined.attachments;
        true
    }

    /// Closes composer menus, previews, and confirmations that refer to replaced contents.
    pub(crate) fn reset_composer_transients(&mut self) {
        self.slash_menu_open = false;
        self.slash_menu_selected = 0;
        self.slash_menu_navigated = false;
        self.mention_menu_open = false;
        self.mention_trigger = None;
        self.mention_selected = 0;
        self.knowledge_preview_hits.clear();
        self.preview_attachment_id = None;
        self.pending_over_budget_confirm = false;
        self.clear_over_context_confirm();
        self.pending_text_only_images_confirm = false;
    }

    /// Computes live estimated tokens for the composer draft plus all attached files/images.
    #[must_use]
    pub fn composer_token_estimate(&self, draft_text: &str) -> usize {
        self.next_turn_estimate(draft_text).draft_readout_tokens
    }
}
