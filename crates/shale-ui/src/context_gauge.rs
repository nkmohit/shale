//! Inputs and memoized result of the context gauge.
//!
//! The composer and the inspector ask for the next-turn budget on every frame, so the
//! result is kept until something it depends on changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};

use shale_core::{
    Attachment, AttachmentId, ContextWindowBudget, ImageSize, ImageTokenRule,
    KNOWLEDGE_RESERVE_TOKENS, ProviderKind, RequestContents, TokenMeasurement, calibration_factor,
    estimate_attachment_tokens, inline_image_data,
};

/// Estimates of text attachments kept at once. Far more than a composer holds.
const MAX_CACHED_TEXT_ATTACHMENTS: usize = 64;

/// What the next request carries, as known to the UI state.
#[derive(Clone, Copy)]
pub(crate) struct NextRequest<'a> {
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: &'a str,
    pub(crate) context_window: usize,
    pub(crate) reserved_output_tokens: usize,
    pub(crate) system_prompt: Option<&'a str>,
    /// History without its images, which cost a different amount on each model.
    pub(crate) history_text_tokens: usize,
    pub(crate) history_images: &'a [AttachmentId],
    pub(crate) draft_text: &'a str,
    pub(crate) draft_attachments: &'a [Attachment],
    pub(crate) uses_knowledge: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ContextGauge {
    /// Read from the image headers by the engine. An image that is missing here is
    /// estimated high.
    image_sizes: HashMap<AttachmentId, ImageSize>,
    /// Counts the updates of `image_sizes`, so the memoized budget notices them.
    image_sizes_revision: u64,
    tool_schema_tokens: usize,
    /// Latest ratio between reported and estimated input tokens of each model.
    calibration: HashMap<(ProviderKind, String), f64>,
    /// Estimates of draft attachments other than images. Working them out decodes the text.
    text_attachment_tokens: RefCell<HashMap<AttachmentId, usize>>,
    latest: RefCell<Option<(u64, ContextWindowBudget)>>,
    #[cfg(test)]
    computations: std::cell::Cell<u64>,
}

impl ContextGauge {
    pub(crate) fn apply(&mut self, measurement: TokenMeasurement) {
        match measurement {
            TokenMeasurement::Images { sizes } => {
                self.image_sizes.extend(sizes);
                self.image_sizes_revision += 1;
            }
            TokenMeasurement::ToolSchemas { tokens } => self.tool_schema_tokens = tokens,
            TokenMeasurement::Request {
                provider,
                model_id,
                estimated_tokens,
                reported_input_tokens,
            } => {
                if let Some(factor) =
                    calibration_factor(provider, estimated_tokens, reported_input_tokens)
                {
                    self.calibration.insert((provider, model_id), factor);
                }
            }
        }
    }

    pub(crate) fn image_tokens(&self, id: AttachmentId, rule: ImageTokenRule) -> usize {
        rule.tokens(self.image_sizes.get(&id).copied())
    }

    pub(crate) fn attachment_tokens(&self, att: &Attachment, rule: ImageTokenRule) -> usize {
        if inline_image_data(att).is_some() {
            return self.image_tokens(att.id, rule);
        }
        let mut cache = self.text_attachment_tokens.borrow_mut();
        if let Some(&tokens) = cache.get(&att.id) {
            return tokens;
        }
        if cache.len() >= MAX_CACHED_TEXT_ATTACHMENTS {
            cache.clear();
        }
        let tokens = estimate_attachment_tokens(att);
        cache.insert(att.id, tokens);
        tokens
    }

    pub(crate) fn budget(&self, next: &NextRequest<'_>) -> ContextWindowBudget {
        let factor = self
            .calibration
            .get(&(next.provider, next.model_id.to_owned()))
            .copied()
            .unwrap_or(1.0);
        let key = self.key(next, factor);
        if let Some((latest_key, budget)) = *self.latest.borrow()
            && latest_key == key
        {
            return budget;
        }

        #[cfg(test)]
        self.computations.set(self.computations.get() + 1);
        let rule = ImageTokenRule::for_model(next.provider, next.model_id);
        let draft_attachment_tokens: Vec<usize> = next
            .draft_attachments
            .iter()
            .map(|attachment| self.attachment_tokens(attachment, rule))
            .collect();
        let history_tokens = next
            .history_images
            .iter()
            .fold(next.history_text_tokens, |total, &id| {
                total.saturating_add(self.image_tokens(id, rule))
            });
        let breakdown = RequestContents {
            system_prompt: next.system_prompt,
            history_tokens,
            draft_text: next.draft_text,
            draft_attachment_tokens: &draft_attachment_tokens,
            tools_tokens: self.tool_schema_tokens,
            retrieval_tokens: if next.uses_knowledge {
                KNOWLEDGE_RESERVE_TOKENS
            } else {
                0
            },
        }
        .breakdown()
        .scaled(factor);
        let budget = ContextWindowBudget::for_request(
            breakdown,
            next.context_window,
            next.reserved_output_tokens,
        );
        *self.latest.borrow_mut() = Some((key, budget));
        budget
    }

    /// Hash of everything the budget depends on. The text of an attachment never changes
    /// under the same id.
    fn key(&self, next: &NextRequest<'_>, factor: f64) -> u64 {
        let mut hasher = DefaultHasher::new();
        (
            next.provider,
            next.model_id,
            next.context_window,
            next.reserved_output_tokens,
            next.system_prompt,
            next.history_text_tokens,
            next.history_images,
            next.draft_text,
            next.uses_knowledge,
        )
            .hash(&mut hasher);
        for attachment in next.draft_attachments {
            attachment.id.hash(&mut hasher);
        }
        (
            self.image_sizes_revision,
            self.tool_schema_tokens,
            factor.to_bits(),
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    #[cfg(test)]
    pub(crate) fn computations(&self) -> u64 {
        self.computations.get()
    }
}
