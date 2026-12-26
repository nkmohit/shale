//! Inputs and memoized result of the context gauge.
//!
//! The composer and the inspector ask for the next-turn budget on every frame, so the
//! result is kept until something it depends on changes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use shale_core::{
    Attachment, AttachmentId, ContextWindowBudget, ConversationId, ImageSize, ImageTokenRule,
    KNOWLEDGE_RESERVE_TOKENS, MESSAGE_OVERHEAD_TOKENS, MessageId, ProviderKind, RequestContents,
    TokenCalibration, TokenMeasurement, estimate_attachment_tokens, inline_image_data,
    max_input_tokens, scale_tokens,
};

/// Estimates of text attachments kept at once. Far more than a composer holds.
const MAX_CACHED_TEXT_ATTACHMENTS: usize = 64;

/// What the next request carries, as known to the UI state.
#[derive(Clone, Copy)]
pub(crate) struct NextRequest<'a> {
    pub(crate) conversation_id: Option<ConversationId>,
    /// Messages on the active path, which the request sends as its history.
    pub(crate) path_rows: &'a HashMap<MessageId, usize>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: &'a str,
    pub(crate) context_window: Option<usize>,
    pub(crate) reserved_output_tokens: usize,
    pub(crate) system_prompt: Option<&'a str>,
    /// History without its images, which cost a different amount on each model.
    pub(crate) history_text_tokens: usize,
    pub(crate) history_images: &'a [AttachmentId],
    pub(crate) draft_text: &'a str,
    pub(crate) draft_attachments: &'a [Attachment],
    pub(crate) uses_knowledge: bool,
    /// False if the engine sends no tools to this model.
    pub(crate) offers_tools: bool,
    pub(crate) image_rule: ImageTokenRule,
}

/// All token counts shown for the next request. They come from one calculation, so the
/// attachment chips and the draft readout agree with the gauge beside them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NextTurnEstimate {
    pub(crate) budget: ContextWindowBudget,
    /// `true` when the model's context window (or provider input cap) is known.
    pub(crate) context_window_known: bool,
    /// One entry per staged attachment, adding up to `budget.breakdown.attachment_tokens`.
    pub(crate) attachment_tokens: Vec<usize>,
    /// The draft and its attachments. Unlike the "Current draft" row this leaves out the few
    /// tokens that frame the message, so an empty draft shows nothing.
    pub(crate) draft_readout_tokens: usize,
}

type ModelKey = (ProviderKind, String);

#[derive(Debug, Clone, Default)]
pub(crate) struct ContextGauge {
    /// Read from the image headers by the engine. An image that is missing here is
    /// estimated high.
    image_sizes: HashMap<AttachmentId, ImageSize>,
    /// Counts the updates of `image_sizes`, so the memoized budget notices them.
    image_sizes_revision: u64,
    tool_schema_tokens: usize,
    /// Counts the updates of both calibration maps, for the same reason.
    calibration_revision: u64,
    /// Latest comparison of reported and estimated input tokens of each model.
    calibration: HashMap<ModelKey, TokenCalibration>,
    /// Same for each conversation, with the reply to the measured request. Only a path that
    /// holds this reply repeats the measured text.
    conversation_calibration: HashMap<(ConversationId, ModelKey), (MessageId, TokenCalibration)>,
    /// Estimates of draft attachments other than images. Working them out decodes the text.
    text_attachment_tokens: RefCell<HashMap<AttachmentId, usize>>,
    latest: RefCell<Option<(u64, Arc<NextTurnEstimate>)>>,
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
                conversation_id,
                message_id,
                provider,
                model_id,
                estimated_tokens,
                reported_input_tokens,
            } => {
                if let Some(calibration) =
                    TokenCalibration::new(provider, estimated_tokens, reported_input_tokens)
                {
                    let model = (provider, model_id);
                    self.calibration.insert(model.clone(), calibration);
                    self.conversation_calibration
                        .insert((conversation_id, model), (message_id, calibration));
                    self.calibration_revision += 1;
                }
            }
        }
    }

    pub(crate) fn image_tokens(&self, id: AttachmentId, rule: ImageTokenRule) -> usize {
        rule.tokens(self.image_sizes.get(&id).copied())
    }

    fn text_attachment_tokens(&self, att: &Attachment) -> usize {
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

    pub(crate) fn estimate(&self, next: &NextRequest<'_>) -> Arc<NextTurnEstimate> {
        let key = self.key(next);
        if let Some((latest_key, estimate)) = &*self.latest.borrow()
            && *latest_key == key
        {
            return Arc::clone(estimate);
        }

        #[cfg(test)]
        self.computations.set(self.computations.get() + 1);
        let is_image = |attachment: &Attachment| inline_image_data(attachment).is_some();
        let text_attachments: Vec<usize> = next
            .draft_attachments
            .iter()
            .map(|attachment| {
                if is_image(attachment) {
                    0
                } else {
                    self.text_attachment_tokens(attachment)
                }
            })
            .collect();
        let text = RequestContents {
            system_prompt: next.system_prompt,
            history_tokens: next.history_text_tokens,
            draft_text: next.draft_text,
            draft_attachment_tokens: &text_attachments,
            tools_tokens: if next.offers_tools {
                self.tool_schema_tokens
            } else {
                0
            },
            retrieval_tokens: if next.uses_knowledge {
                KNOWLEDGE_RESERVE_TOKENS
            } else {
                0
            },
        }
        .breakdown();
        let calibration = self.calibration_for(next);
        let new_text_factor = calibration.map_or(1.0, |(found, _)| found.new_text_factor());
        let mut breakdown =
            calibration.map_or(text, |(found, same_path)| found.correct(text, same_path));

        // Images join after the correction, which was learned from text alone.
        let rule = next.image_rule;
        let attachment_tokens: Vec<usize> = next
            .draft_attachments
            .iter()
            .zip(&text_attachments)
            .map(|(attachment, &tokens)| {
                if is_image(attachment) {
                    self.image_tokens(attachment.id, rule)
                } else {
                    scale_tokens(tokens, new_text_factor)
                }
            })
            .collect();
        breakdown.attachment_tokens = attachment_tokens
            .iter()
            .fold(0, |total, &tokens| total.saturating_add(tokens));
        breakdown.history_tokens = next
            .history_images
            .iter()
            .fold(breakdown.history_tokens, |total, &id| {
                total.saturating_add(self.image_tokens(id, rule))
            });

        let (budget, context_window_known) =
            match (next.context_window, max_input_tokens(next.model_id)) {
                (Some(window), max_in) => (
                    ContextWindowBudget::for_request(
                        breakdown,
                        window,
                        next.reserved_output_tokens,
                        max_in,
                    ),
                    true,
                ),
                (None, Some(max_in)) => {
                    let mut budget = ContextWindowBudget::from_breakdown(
                        breakdown,
                        max_in,
                        shale_core::BudgetThresholds::default(),
                    );
                    budget.reserved_output_tokens = next.reserved_output_tokens;
                    (budget, true)
                }
                (None, None) => (
                    ContextWindowBudget::for_unknown_window(breakdown, next.reserved_output_tokens),
                    false,
                ),
            };
        let estimate = Arc::new(NextTurnEstimate {
            budget,
            context_window_known,
            draft_readout_tokens: scale_tokens(
                text.draft_tokens.saturating_sub(MESSAGE_OVERHEAD_TOKENS),
                new_text_factor,
            )
            .saturating_add(breakdown.attachment_tokens),
            attachment_tokens,
        });
        *self.latest.borrow_mut() = Some((key, Arc::clone(&estimate)));
        estimate
    }

    /// The calibration for the next request, and whether that request repeats the measured one.
    fn calibration_for(&self, next: &NextRequest<'_>) -> Option<(TokenCalibration, bool)> {
        let model = (next.provider, next.model_id.to_owned());
        let latest = self.calibration.get(&model).copied()?;
        let same_path = next
            .conversation_id
            .and_then(|id| self.conversation_calibration.get(&(id, model)))
            .filter(|(reply, _)| next.path_rows.contains_key(reply));
        Some(same_path.map_or((latest, false), |&(_, calibration)| (calibration, true)))
    }

    /// Hash of everything the budget depends on. The text of an attachment never changes
    /// under the same id.
    fn key(&self, next: &NextRequest<'_>) -> u64 {
        let mut hasher = DefaultHasher::new();
        (
            next.conversation_id,
            // Stands for the path: the measured reply is on it or not.
            self.calibration_for(next)
                .is_some_and(|(_, same_path)| same_path),
            next.provider,
            next.model_id,
            next.context_window,
            next.reserved_output_tokens,
            next.system_prompt,
            next.history_text_tokens,
            next.history_images,
            next.draft_text,
            (next.uses_knowledge, next.offers_tools, next.image_rule),
        )
            .hash(&mut hasher);
        for attachment in next.draft_attachments {
            attachment.id.hash(&mut hasher);
        }
        (
            self.image_sizes_revision,
            self.tool_schema_tokens,
            self.calibration_revision,
        )
            .hash(&mut hasher);
        hasher.finish()
    }

    #[cfg(test)]
    pub(crate) fn computations(&self) -> u64 {
        self.computations.get()
    }
}
