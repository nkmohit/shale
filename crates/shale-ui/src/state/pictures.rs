//! Pictures: attached ones with their limits, and generated ones.

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, AttachmentRefusal, ImageSize, ImageTokenRule,
    ImageUsage, Message, MessageId, NotificationLevel, ProviderId, ProviderKind, RequestLimits,
    TokenMeasurement, is_image_generation_model, request_limits,
};

use crate::theme::count_label;

use super::ShaleUiState;
use super::notifications::default_toast_duration_ms;

/// Running total of the images in the composer, as shown next to their chips. The count is zero
/// for a message without images that comes after too many of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerImageTotal {
    pub count: usize,
    pub size_bytes: u64,
    /// Whether the oldest images of the conversation will be left out of the next request.
    pub is_over_limit: bool,
}

impl ShaleUiState {
    /// Documented limits for one request to the active provider and model.
    #[must_use]
    pub fn active_request_limits(&self) -> RequestLimits {
        // A restored draft can go to another model than that of the window.
        let selection = self.composer_model();
        let provider = selection.provider;
        let provider_id = self.request_card_id(&selection);
        let base_url = self
            .providers
            .iter()
            .find(|config| Some(config.id) == provider_id)
            .map_or(provider.default_base_url(), |config| {
                config.base_url.as_str()
            });
        let context_window = self
            .model_info(provider, &selection.model_id)
            .filter(|model| model.provider_kind == provider)
            .map(|model| model.context_window);
        request_limits(provider, base_url, context_window)
    }

    /// Images of the messages that the next turn replays: all of the active branch, or those
    /// before the message being edited.
    fn replayed_images(&self) -> ImageUsage {
        self.ensure_active_path_cache();
        let cache = self.active_path_cache.borrow();
        self.editing_message_id
            .and_then(|id| cache.row_index_by_id.get(&id))
            .map_or_else(
                || cache.images_before_row.last(),
                |row| cache.images_before_row.get(*row),
            )
            .copied()
            .unwrap_or_default()
    }

    /// Number and total size of the images in the composer, or `None` when it has none and all
    /// earlier images fit into the next request.
    #[must_use]
    pub fn composer_image_total(&self) -> Option<ComposerImageTotal> {
        let images = || {
            self.composer_attachments
                .iter()
                .filter(|attachment| attachment.kind == AttachmentKind::Image)
        };
        let count = images().count();
        // A text-only model gets no earlier image, and the user is told so on its own. An
        // image model gets only the prompt.
        let model = self.composer_model();
        let replayed = if self.active_model_vision_support() == Some(false)
            || self.is_image_model(model.provider, &model.model_id)
        {
            ImageUsage::default()
        } else {
            self.replayed_images()
        };
        if count == 0 && replayed.images == 0 {
            return None;
        }
        let new_images = ImageUsage::of_new(&self.composer_attachments);
        let is_over_limit = !self
            .active_request_limits()
            .allows(replayed.plus(new_images));
        (count > 0 || is_over_limit).then(|| ComposerImageTotal {
            count,
            size_bytes: images().map(|image| image.size_bytes).sum(),
            is_over_limit,
        })
    }

    /// Adds `attachment` to the composer, or tells the user why one more does not fit into a
    /// request to the active provider. Returns whether it was added.
    pub fn attach_to_composer(&mut self, attachment: Attachment) -> bool {
        let limits = self.active_request_limits();
        match limits.check_new_attachment(&self.composer_attachments, &attachment) {
            Ok(()) => {
                self.composer_attachments.push(attachment);
                true
            }
            Err(refusal) => {
                self.notify_attachment_refused(attachment.name, refusal);
                false
            }
        }
    }

    /// Shows one notification for all attachments refused in a row, because a drop or paste
    /// can hold hundreds.
    pub(crate) fn notify_attachment_refused(&mut self, name: String, refusal: AttachmentRefusal) {
        const KEY: &str = "attachment-refused";
        const MAX_NAMED: usize = 3;

        let is_showing = self
            .notifications
            .iter()
            .any(|toast| toast.key.as_deref() == Some(KEY));
        if !is_showing {
            self.refused_attachments.clear();
        }
        self.refused_attachments.push(name);
        let mut names: Vec<String> = self
            .refused_attachments
            .iter()
            .take(MAX_NAMED)
            .map(|name| format!("`{name}`"))
            .collect();
        if self.refused_attachments.len() > MAX_NAMED {
            names.push(format!(
                "{} more",
                self.refused_attachments.len() - MAX_NAMED
            ));
        }
        self.upsert_keyed_notification(
            KEY,
            NotificationLevel::Warning,
            "Attachment Not Added",
            format!(
                "{} did not fit: with {}, {refusal}.",
                names.join(", "),
                self.active_provider.display_name()
            ),
            Some(default_toast_duration_ms(NotificationLevel::Warning)),
        );
    }

    /// Returns `true` when images are staged and the active model is known to be text-only.
    /// Models with unknown vision support never count as text-only.
    #[must_use]
    pub fn staged_images_unsupported(&self) -> bool {
        self.composer_attachments
            .iter()
            .any(Attachment::has_image_data)
            && self.active_model_vision_support() == Some(false)
    }

    /// Returns `true` when the active composer model accepts native PDF document parts.
    #[must_use]
    pub fn active_model_supports_native_pdf(&self) -> bool {
        let model = self.composer_model();
        shale_core::supports_native_pdf(
            model.provider,
            &model.model_id,
            self.active_model_vision_support(),
        )
    }

    /// Returns `true` when prompts sent to this model produce images, according to
    /// the loaded catalog or, when the model is not listed, its id.
    #[must_use]
    pub fn is_image_model(&self, provider: ProviderKind, model_id: &str) -> bool {
        self.models
            .iter()
            .find(|m| m.provider_kind == provider && m.id == model_id)
            .map_or_else(
                || is_image_generation_model(model_id),
                |m| m.supports_image_output,
            )
    }

    /// Resolves which model answers `/image`: the active model when it generates
    /// images, else the first image model of the active provider, else the first one
    /// of any other configured provider.
    #[must_use]
    pub fn image_generation_target(&self) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        let model = self.composer_model();
        if self.is_image_model(model.provider, &model.model_id) {
            return Some((model.provider_id, model.provider, model.model_id));
        }
        let options = self.model_picker_options();
        let local_only = self.stays_on_this_computer();
        let usable = || {
            options.iter().filter(move |opt| {
                opt.supports_image_output
                    && opt.is_configured
                    && (!local_only || self.is_local_card(opt.provider_id, opt.provider))
            })
        };
        usable()
            .find(|opt| {
                opt.provider == model.provider
                    && (model.provider_id.is_none() || opt.provider_id == model.provider_id)
            })
            .or_else(|| usable().next())
            .map(|opt| (opt.provider_id, opt.provider, opt.model_id.clone()))
    }

    /// Returns `true` when sending `draft` asks for a picture: through `/image`, or because
    /// an image model is selected.
    #[must_use]
    pub fn draft_makes_image(&self, draft: &str) -> bool {
        let model = self.composer_model();
        is_image_command(draft) || self.is_image_model(model.provider, &model.model_id)
    }

    /// Resolves the image model that `draft` goes to, or `None` when the draft is not for a
    /// picture or no image model is available.
    #[must_use]
    pub fn draft_image_target(
        &self,
        draft: &str,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if is_image_command(draft) {
            return self.composer_image_target();
        }
        self.draft_makes_image(draft).then(|| {
            let model = self.composer_model();
            (model.provider_id, model.provider, model.model_id)
        })
    }

    /// Says what a picture request made from `draft` sends, and to whom. Returns `None` when
    /// `draft` does not ask for a picture or nothing can answer it.
    #[must_use]
    pub fn image_send_summary(&self, draft: &str) -> Option<String> {
        let (provider_id, provider, model_id) = self.draft_image_target(draft)?;
        let provider_label = provider_id
            .and_then(|id| self.providers.iter().find(|cfg| cfg.id == id))
            .map_or_else(
                || provider.display_name().to_owned(),
                |cfg| cfg.display_name.clone(),
            );
        let model_label = self
            .models
            .iter()
            .find(|m| m.provider_kind == provider && m.id == model_id)
            .map_or(model_id.as_str(), |m| m.display_name.as_str());
        let attached = match self.composer_attachments.len() {
            0 => String::new(),
            n => format!(
                " and {}",
                count_label(n as u64, "attachment", "attachments")
            ),
        };
        Some(format!(
            "Sends only this prompt{attached} to {provider_label} ({model_label}), not the rest of the chat."
        ))
    }

    /// Resolves the model that regenerates `message`.
    ///
    /// This is the active model, except that a reply produced by an image model goes
    /// back to that model. `/image` does not change the active model, so using it here
    /// would answer the image prompt with text.
    ///
    /// Returns `None` if that model is hosted and the active preset keeps the chat on this
    /// computer. Nothing may be sent then: see
    /// [`notify_no_local_image_model`](Self::notify_no_local_image_model).
    #[must_use]
    pub fn regenerate_target(
        &self,
        message: &Message,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if let (Some(provider), Some(model_id)) = (message.provider_id, message.model_id.as_deref())
            && self.is_image_model(provider, model_id)
            && !self.is_image_model(self.active_provider, &self.active_model_id)
        {
            let provider_id = self.provider_id_for_model(provider, model_id);
            if self.stays_on_this_computer() && !self.is_local_card(provider_id, provider) {
                return None;
            }
            return Some((provider_id, provider, model_id.to_owned()));
        }
        Some((
            self.active_provider_id,
            self.active_provider,
            self.active_model_id.clone(),
        ))
    }

    /// Tells the user why a preset that keeps the chat on this computer makes no picture.
    pub fn notify_no_local_image_model(&mut self) {
        self.push_notification(
            NotificationLevel::Warning,
            "No Image Model",
            "This preset keeps your chat on this computer, and no local image model is available. Select another preset to use a hosted one.",
        );
    }

    /// Returns the image model that answered user message `message_id` on the active
    /// branch, when the selected chat model would answer an edit of it with text.
    pub(super) fn image_model_behind_reply(
        &self,
        message_id: MessageId,
    ) -> Option<(ProviderKind, String)> {
        let tree = self.active_tree.as_ref()?;
        let reply = tree
            .current_active_path()
            .into_iter()
            .find(|m| m.parent_id == Some(message_id))?;
        let (provider, model_id) = (reply.provider_id?, reply.model_id.as_deref()?);
        (self.is_image_model(provider, model_id)
            && !self.is_image_model(self.active_provider, &self.active_model_id))
        .then(|| (provider, model_id.to_owned()))
    }

    /// Resolves which model answers `/image` in the composer: while a message is being
    /// edited, the image model that answered it if that is still configured, else
    /// [`image_generation_target`](Self::image_generation_target).
    #[must_use]
    pub fn composer_image_target(&self) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        self.editing_message_id
            .and_then(|id| self.image_model_behind_reply(id))
            .and_then(|(provider, model_id)| {
                self.model_picker_options()
                    .into_iter()
                    .find(|opt| {
                        opt.is_configured
                            && opt.provider == provider
                            && opt.model_id == model_id
                            && (self.is_local_card(opt.provider_id, provider)
                                || !self.stays_on_this_computer())
                    })
                    .map(|opt| (opt.provider_id, opt.provider, opt.model_id))
            })
            .or_else(|| self.image_generation_target())
    }

    pub(super) fn image_token_rule(&self) -> ImageTokenRule {
        // The engine leaves pictures out of requests to such a model.
        if self.active_model_vision_support() == Some(false) {
            return ImageTokenRule::Flat(0);
        }
        let model = self.composer_model();
        ImageTokenRule::for_model(model.provider, &model.model_id)
    }

    /// Records the size of an image that the UI itself created, such as a pasted one.
    pub(crate) fn record_image_size(&mut self, id: AttachmentId, size: ImageSize) {
        self.context_gauge.apply(TokenMeasurement::Images {
            sizes: vec![(id, size)],
        });
    }
}

/// Returns `true` when `draft` starts with the `/image` command.
fn is_image_command(draft: &str) -> bool {
    shale_core::parse_slash_invocation(draft).is_some_and(|(command, _)| command == "/image")
}
