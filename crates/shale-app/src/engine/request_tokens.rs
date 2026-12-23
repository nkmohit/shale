//! Token facts for the context gauge that are worked out off the UI thread: the sizes of
//! attached images, and how the estimate of a request compares with the provider's count.

use shale_core::{
    Attachment, CoreEvent, ImageSize, ImageTokenRule, ProviderKind, RequestContents,
    TokenMeasurement, TokenUsage, estimate_message_tokens_for, estimate_tool_schema_tokens,
    inline_image_data,
};
use shale_providers::ChatRequest;

use super::EngineState;

impl EngineState {
    /// Announces the sizes of all images that `event` brings to the UI, which must know them
    /// before it estimates the conversation. Each image header is read once per app run.
    pub(super) fn emit_image_sizes_for(&self, event: &CoreEvent) {
        let sizes = match event {
            CoreEvent::ConversationLoaded { tree } => {
                self.image_sizes(tree.all_messages().flat_map(|m| &m.attachments))
            }
            CoreEvent::MessageAdded { message, .. } => self.image_sizes(&message.attachments),
            CoreEvent::ContextAttachmentReady { attachment, .. } => {
                self.image_sizes(std::iter::once(attachment))
            }
            _ => return,
        };
        if !sizes.is_empty() {
            self.emit(CoreEvent::TokensMeasured(TokenMeasurement::Images {
                sizes,
            }));
        }
    }

    fn image_sizes<'a>(
        &self,
        attachments: impl IntoIterator<Item = &'a Attachment>,
    ) -> Vec<(shale_core::AttachmentId, ImageSize)> {
        let Ok(mut known) = self.image_sizes.lock() else {
            return Vec::new();
        };
        attachments
            .into_iter()
            .filter_map(|attachment| {
                let data = inline_image_data(attachment)?;
                let size = *known
                    .entry(attachment.id)
                    .or_insert_with(|| ImageSize::from_base64(data));
                Some((attachment.id, size?))
            })
            .collect()
    }

    /// Reports the estimate of a finished request together with the provider's own count.
    ///
    /// Both describe the same round of the tool loop, after tool outputs were shortened, so
    /// the ratio only holds the error of the estimate.
    pub(super) fn emit_request_measurement(
        &self,
        request: &ChatRequest,
        provider: ProviderKind,
        usage: &TokenUsage,
    ) {
        if usage.input_tokens == 0 {
            return;
        }
        let rule = ImageTokenRule::for_model(provider, &request.model);
        let history_tokens = request.messages.iter().fold(0usize, |total, message| {
            total.saturating_add(estimate_message_tokens_for(message, rule))
        });
        let contents = RequestContents {
            system_prompt: request.params.system_prompt.as_deref(),
            history_tokens,
            tools_tokens: estimate_tool_schema_tokens(&request.tools),
            ..RequestContents::default()
        };
        self.emit(CoreEvent::TokensMeasured(TokenMeasurement::Request {
            provider,
            model_id: request.model.clone(),
            estimated_tokens: contents.breakdown().total(),
            reported_input_tokens: usage.input_tokens,
        }));
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{AttachmentId, AttachmentKind, Conversation, ConversationTree, Message};

    use super::super::tests::test_engine_state;
    use super::*;

    #[test]
    fn image_sizes_arrive_before_the_conversation_that_holds_the_images() {
        let (state, mut events) = test_engine_state();
        let conversation = Conversation::new("Screenshots");
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0DIHDR".to_vec();
        png.extend(2_560u32.to_be_bytes());
        png.extend(1_600u32.to_be_bytes());
        let image = |bytes: &[u8]| Attachment {
            id: AttachmentId::new(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 1,
            path: None,
            data_base64: Some(shale_core::encode_base64(bytes)),
        };
        let mut message = Message::user(conversation.id, None, "Look");
        message.attachments = vec![image(&png), image(b"damaged")];
        let readable = message.attachments[0].id;
        let tree = ConversationTree::from_messages(conversation, vec![message]).unwrap();

        state.emit(CoreEvent::ConversationLoaded {
            tree: Box::new(tree),
        });

        let expected = CoreEvent::TokensMeasured(TokenMeasurement::Images {
            sizes: vec![(
                readable,
                ImageSize {
                    width: 2_560,
                    height: 1_600,
                },
            )],
        });
        assert_eq!(events.try_recv().unwrap(), expected);
        assert!(matches!(
            events.try_recv().unwrap(),
            CoreEvent::ConversationLoaded { .. }
        ));
        assert!(events.try_recv().is_err());
        // The damaged image is remembered too, so it is not read again.
        assert_eq!(state.image_sizes.lock().unwrap().len(), 2);
    }
}
