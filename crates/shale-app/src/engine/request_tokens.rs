//! Token facts for the context gauge that are worked out off the UI thread: the sizes of
//! attached images, and how the estimate of a request compares with the provider's count.

use shale_core::{
    Attachment, AttachmentKind, CoreEvent, ImageSize, Message, ProviderKind, RequestContents,
    TokenMeasurement, TokenUsage, estimate_message_tokens, estimate_tool_schema_tokens,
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
            CoreEvent::McpContextReady { attachments, .. } => self.image_sizes(attachments),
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
                let (len, size) = known
                    .entry(attachment.id)
                    .or_insert_with(|| (data.len(), ImageSize::from_base64(data)));
                if *len != data.len() {
                    (*len, *size) = (data.len(), ImageSize::from_base64(data));
                }
                Some((attachment.id, (*size)?))
            })
            .collect()
    }

    /// Reports the estimate of a finished request together with the provider's own count.
    ///
    /// Both describe the same round of the tool loop, after tool outputs were shortened, so
    /// the ratio only holds the error of the estimate. A request with images is not reported:
    /// their cost is an upper bound for some models, and that error must not change how text
    /// is counted. Neither is one with the provider's own web search, because the provider adds
    /// the search results to its count.
    pub(super) fn emit_request_measurement(
        &self,
        reply: &Message,
        request: &ChatRequest,
        provider: ProviderKind,
        usage: &TokenUsage,
    ) {
        let has_images = request.messages.iter().any(|message| {
            message
                .attachments
                .iter()
                .any(|attachment| attachment.kind == AttachmentKind::Image)
                || message
                    .tool_calls
                    .iter()
                    .filter_map(|call| call.output.as_ref())
                    .any(|output| output.images().next().is_some())
        });
        if usage.input_tokens == 0 || has_images || request.native_web_search {
            return;
        }
        let history_tokens = request.messages.iter().fold(0usize, |total, message| {
            total.saturating_add(estimate_message_tokens(message))
        });
        let contents = RequestContents {
            system_prompt: request.params.system_prompt.as_deref(),
            history_tokens,
            // The request keeps its list after a retry without tools.
            tools_tokens: if request.tools_were_rejected() {
                0
            } else {
                estimate_tool_schema_tokens(&request.tools)
            },
            ..RequestContents::default()
        };
        self.emit(CoreEvent::TokensMeasured(TokenMeasurement::Request {
            conversation_id: reply.conversation_id,
            message_id: reply.id,
            provider,
            model_id: request.model.clone(),
            estimated_tokens: contents.breakdown().total(),
            reported_input_tokens: usage.input_tokens,
        }));
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{AttachmentId, Conversation, ConversationId, ConversationTree};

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
            blob_sha256: None,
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

    #[test]
    fn only_requests_of_plain_text_are_measured() {
        let (state, mut events) = test_engine_state();
        let conversation_id = ConversationId::new();
        let mut question = Message::user(conversation_id, None, "What is wrong here?");
        let reply = Message::assistant(
            conversation_id,
            Some(question.id),
            ProviderKind::OpenRouter,
            "a-model",
            "",
            shale_core::MessageStatus::Streaming,
        );
        let usage = TokenUsage {
            input_tokens: 2_000,
            ..TokenUsage::default()
        };
        let measure = |question: &Message| {
            let request = ChatRequest::new(
                "a-model",
                vec![question.clone()],
                shale_core::ModelParams::default(),
            );
            state.emit_request_measurement(&reply, &request, ProviderKind::OpenRouter, &usage);
        };

        measure(&question);
        assert!(matches!(
            events.try_recv().unwrap(),
            CoreEvent::TokensMeasured(TokenMeasurement::Request { message_id, .. })
                if message_id == reply.id
        ));

        let with_search = ChatRequest::new(
            "a-model",
            vec![question.clone()],
            shale_core::ModelParams::default(),
        )
        .with_native_web_search(true);
        state.emit_request_measurement(&reply, &with_search, ProviderKind::OpenRouter, &usage);
        assert!(events.try_recv().is_err());

        question.attachments.push(Attachment {
            id: AttachmentId::new(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 1,
            path: None,
            data_base64: Some("AAAA".into()),
            blob_sha256: None,
        });
        measure(&question);
        assert!(events.try_recv().is_err());
    }
}
