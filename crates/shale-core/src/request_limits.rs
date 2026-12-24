//! Documented provider limits for a whole request, shared by the composer and the engine.
//!
//! They live here and not next to the per-image limits in `shale-providers`, because the
//! composer checks new attachments against them and `shale-ui` cannot depend on a network
//! crate.

use std::fmt;

use crate::provider::ProviderKind;
use crate::tree::{Attachment, AttachmentKind};

/// Largest image, in decoded bytes, that is stored with a new message. The engine shrinks
/// larger ones before that, so this is also the most that a new image adds to a request.
pub const MAX_STORED_IMAGE_BYTES: usize = 5_000_000 / 4 * 3;

/// Room that the composer leaves for the text, tools and earlier replies of a request.
/// The engine measures them when it builds the request.
const COMPOSER_TEXT_RESERVE_BYTES: usize = 1_000_000;

/// JSON around the data of one image, such as its MIME type and the field names.
const IMAGE_JSON_BYTES: usize = 256;

/// Longest text of an attached file that is sent. Mirrors the cap of the providers crate.
const MAX_ATTACHED_TEXT_BYTES: usize = 512 * 1024;

const ANTHROPIC_HOST: &str = "api.anthropic.com";

/// What a provider accepts in one request. `None` means that it documents no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestLimits {
    pub max_images: Option<usize>,
    /// Size of the whole request body, in which images are base64-encoded.
    pub max_body_bytes: Option<usize>,
}

/// Documented limits of a request to a model with `context_window` tokens, if known.
/// Checked in December 2026.
#[must_use]
pub fn request_limits(
    kind: ProviderKind,
    base_url: &str,
    context_window: Option<u32>,
) -> RequestLimits {
    match kind {
        // 100 images for models with a 200k-token context window and 600 for all others:
        // https://platform.claude.com/docs/en/build-with-claude/vision#request-limits
        // 128 MB on the first-party API. Other platforms take 20 MB (Amazon Bedrock), 30 MB or
        // 32 MB. A gateway does not show which of them is behind it, so all get the lowest:
        // https://platform.claude.com/docs/en/api/overview#request-size-limits
        ProviderKind::Anthropic => RequestLimits {
            max_images: Some(match context_window {
                Some(tokens) if tokens > 200_000 => 600,
                _ => 100,
            }),
            max_body_bytes: Some(if is_first_party_anthropic(base_url) {
                128_000_000
            } else {
                20_000_000
            }),
        },
        // OpenRouter picks the upstream itself, and documents only that the number of images
        // depends on it. The strictest known upstream is Claude on Amazon Bedrock, with
        // 100 images and 20 MB (pages above):
        // https://openrouter.ai/docs/guides/overview/multimodal/image-understanding
        ProviderKind::OpenRouter => RequestLimits {
            max_images: Some(100),
            max_body_bytes: Some(20_000_000),
        },
        // https://ai.google.dev/gemini-api/docs/image-understanding
        // The page on file input methods says 100 MB, so this takes the lower number.
        ProviderKind::Google => RequestLimits {
            max_images: Some(3_600),
            max_body_bytes: Some(20_000_000),
        },
        // https://developers.openai.com/api/docs/guides/images-vision#image-input-requirements
        // Compatible hosts can be stricter, but share no documented limit.
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => RequestLimits {
            max_images: Some(1_500),
            max_body_bytes: Some(512_000_000),
        },
        // Ollama and LM Studio document no limit.
        ProviderKind::Ollama | ProviderKind::LmStudio => RequestLimits {
            max_images: None,
            max_body_bytes: None,
        },
    }
}

/// Whether `base_url` is the API of Anthropic itself. Amazon Bedrock and other platforms that
/// serve Claude have lower limits.
#[must_use]
pub fn is_first_party_anthropic(base_url: &str) -> bool {
    url_host(base_url) == ANTHROPIC_HOST
}

fn url_host(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    after_scheme
        .split(['/', ':', '?'])
        .next()
        .unwrap_or_default()
}

/// Number of images, and how much they add to a request body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageUsage {
    pub images: usize,
    pub body_bytes: usize,
}

impl ImageUsage {
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
        Self {
            images: self.images.saturating_add(other.images),
            body_bytes: self.body_bytes.saturating_add(other.body_bytes),
        }
    }

    /// What `attachment` adds to a request in its current form. Zero for anything but an
    /// image with data: imports from other apps often carry only the name of an image.
    #[must_use]
    pub fn of(attachment: &Attachment) -> Self {
        let encoded_len = match (attachment.kind, attachment.data_base64.as_deref()) {
            (AttachmentKind::Image, Some(data)) => data.trim().len(),
            _ => 0,
        };
        if encoded_len == 0 {
            return Self::default();
        }
        Self {
            images: 1,
            body_bytes: encoded_len + IMAGE_JSON_BYTES,
        }
    }

    /// The images among attachments that are not sent yet, at the size they have after the
    /// engine has shrunk them.
    #[must_use]
    pub fn of_new(attachments: &[Attachment]) -> Self {
        const MAX_ENCODED: usize = MAX_STORED_IMAGE_BYTES.div_ceil(3) * 4 + IMAGE_JSON_BYTES;
        attachments
            .iter()
            .map(Self::of)
            .fold(Self::default(), |total, usage| {
                total.plus(Self {
                    body_bytes: usage.body_bytes.min(MAX_ENCODED),
                    ..usage
                })
            })
    }
}

/// Why an attachment cannot be added to a message.
///
/// The text says what Shale sends and not what the provider takes, because Shale uses the lowest
/// limit when it cannot know which platform answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentRefusal {
    TooManyImages { max_images: usize },
    RequestTooLarge { max_body_bytes: usize },
}

impl fmt::Display for AttachmentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyImages { max_images } => {
                write!(f, "Shale sends at most {max_images} images in one request")
            }
            Self::RequestTooLarge { max_body_bytes } => write!(
                f,
                "Shale sends at most {} MB in one request",
                max_body_bytes / 1_000_000
            ),
        }
    }
}

impl RequestLimits {
    /// The limit that a request with `usage` and `text_bytes` of other content breaks.
    fn exceeded_by(self, usage: ImageUsage, text_bytes: usize) -> Option<AttachmentRefusal> {
        if let Some(max_images) = self.max_images
            && usage.images > max_images
        {
            return Some(AttachmentRefusal::TooManyImages { max_images });
        }
        let body_bytes = usage
            .body_bytes
            .saturating_add(text_bytes)
            .saturating_add(COMPOSER_TEXT_RESERVE_BYTES);
        self.max_body_bytes
            .filter(|max| body_bytes > *max)
            .map(|max_body_bytes| AttachmentRefusal::RequestTooLarge { max_body_bytes })
    }

    /// Checks whether `new` fits into a message that already has the attachments `current`.
    ///
    /// Images of earlier messages do not count, because the oldest of them are left out of
    /// the request when it gets too large.
    ///
    /// # Errors
    /// Returns the limit that the message would break.
    pub fn check_new_attachment(
        self,
        current: &[Attachment],
        new: &Attachment,
    ) -> Result<(), AttachmentRefusal> {
        let usage = ImageUsage::of_new(current).plus(ImageUsage::of_new(std::slice::from_ref(new)));
        let text_bytes = current
            .iter()
            .chain([new])
            .filter(|attachment| attachment.kind != AttachmentKind::Image)
            .map(|attachment| {
                usize::try_from(attachment.size_bytes)
                    .unwrap_or(usize::MAX)
                    .min(MAX_ATTACHED_TEXT_BYTES)
            })
            .fold(0, usize::saturating_add);
        match self.exceeded_by(usage, text_bytes) {
            // Only another image can break this limit.
            Some(AttachmentRefusal::TooManyImages { .. }) if new.kind != AttachmentKind::Image => {
                Ok(())
            }
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Whether a request with these images leaves enough room for its text.
    #[must_use]
    pub fn allows(self, usage: ImageUsage) -> bool {
        self.exceeded_by(usage, 0).is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AttachmentId;

    fn attachment(kind: AttachmentKind, bytes: usize) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            name: "item".into(),
            mime_type: "image/png".into(),
            kind,
            size_bytes: bytes as u64,
            path: None,
            data_base64: Some("A".repeat(bytes.div_ceil(3) * 4)),
        }
    }

    #[test]
    fn anthropic_limits_depend_on_the_platform_and_the_model() {
        let limits = |url, window| request_limits(ProviderKind::Anthropic, url, window);
        let first_party = ProviderKind::Anthropic.default_base_url();
        assert_eq!(
            limits(first_party, Some(1_000_000)),
            RequestLimits {
                max_images: Some(600),
                max_body_bytes: Some(128_000_000),
            }
        );
        assert_eq!(limits(first_party, Some(200_000)).max_images, Some(100));
        assert_eq!(limits(first_party, None).max_images, Some(100));
        for other in [
            "https://bedrock-mantle.us-east-1.api.aws/anthropic/v1",
            "https://example.services.ai.azure.com/anthropic/v1",
            "https://api.anthropic.com.example.com/v1",
        ] {
            assert_eq!(limits(other, None).max_body_bytes, Some(20_000_000));
        }
    }

    #[test]
    fn image_count_is_limited_but_other_files_can_still_be_added() {
        let limits = request_limits(ProviderKind::OpenRouter, "", None);
        let image = attachment(AttachmentKind::Image, 30);
        let mut current = vec![image.clone(); 99];
        assert_eq!(limits.check_new_attachment(&current, &image), Ok(()));
        current.push(image.clone());
        assert_eq!(
            limits.check_new_attachment(&current, &image),
            Err(AttachmentRefusal::TooManyImages { max_images: 100 })
        );
        let text = attachment(AttachmentKind::File, 30);
        assert_eq!(limits.check_new_attachment(&current, &text), Ok(()));
    }

    #[test]
    fn new_images_count_at_the_size_they_are_stored_with() {
        let limits = request_limits(ProviderKind::Google, "", None);
        // Two 9 MB screenshots are over 20 MB as they are, but get shrunk.
        let screenshot = attachment(AttachmentKind::Image, 9_000_000);
        let mut current = vec![screenshot.clone()];
        assert_eq!(limits.check_new_attachment(&current, &screenshot), Ok(()));
        current.push(screenshot.clone());
        current.push(screenshot.clone());
        assert_eq!(
            limits.check_new_attachment(&current, &screenshot),
            Err(AttachmentRefusal::RequestTooLarge {
                max_body_bytes: 20_000_000
            })
        );
        assert!(limits.allows(ImageUsage::of_new(&current)));
    }

    #[test]
    fn images_without_data_are_not_counted() {
        let mut imported = attachment(AttachmentKind::Image, 30);
        imported.data_base64 = None;
        assert_eq!(ImageUsage::of(&imported), ImageUsage::default());
    }

    #[test]
    fn local_servers_have_no_limit() {
        let limits = request_limits(ProviderKind::Ollama, "", None);
        assert!(limits.allows(ImageUsage {
            images: 10_000,
            body_bytes: usize::MAX,
        }));
    }
}
