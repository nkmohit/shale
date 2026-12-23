//! Native rendering of model-generated images in the chat timeline and the Arena.
//!
//! Images arrive as base64 attachments. Decoding can take tens of milliseconds for
//! a large file, so it runs on the background executor and the result is kept in a
//! small cache. Each image sits in a box of fixed height, so a finished decode never
//! changes the height of a virtualized row.

use std::collections::VecDeque;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Image, ImageFormat, ObjectFit, SharedString, TestSupportExt as _,
    div, img, prelude::*, px,
};
use shale_core::{
    AppCommand, ArenaSessionId, Attachment, AttachmentId, AttachmentKind, MessageId, Role,
};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// Images kept decoded at once. More than can be on screen in a four-column Arena
/// (four per column), so visible images never evict each other.
const MAX_CACHED_IMAGES: usize = 32;

/// Height of the image box in logical pixels.
const IMAGE_BOX_HEIGHT: f32 = 360.;

/// Where a generated image is stored in the UI state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageOwner {
    Message(MessageId),
    ArenaColumn(ArenaSessionId, usize),
}

#[derive(Clone)]
enum CachedImage {
    Loading,
    Ready(Arc<Image>),
    Failed,
}

/// Least-recently-used cache of decoded images; the front is the oldest entry.
#[derive(Default)]
pub(crate) struct GeneratedImageCache {
    entries: VecDeque<(AttachmentId, CachedImage)>,
}

impl GeneratedImageCache {
    fn get(&mut self, id: AttachmentId) -> Option<CachedImage> {
        let pos = self.entries.iter().position(|(key, _)| *key == id)?;
        let entry = self.entries.remove(pos)?;
        let image = entry.1.clone();
        self.entries.push_back(entry);
        Some(image)
    }

    /// Stores an entry and returns the image it pushed out, whose GPU texture the
    /// caller must release.
    fn insert(&mut self, id: AttachmentId, image: CachedImage) -> Option<Arc<Image>> {
        self.entries.retain(|(key, _)| *key != id);
        self.entries.push_back((id, image));
        if self.entries.len() <= MAX_CACHED_IMAGES {
            return None;
        }
        match self.entries.pop_front() {
            Some((_, CachedImage::Ready(image))) => Some(image),
            _ => None,
        }
    }
}

fn decode_attachment(mime_type: &str, data_base64: &str) -> CachedImage {
    // The type is one of the four accepted for attachments. SVG in particular is not
    // drawn, because an imported chat could carry any markup.
    let format = match mime_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::Webp,
        "image/gif" => ImageFormat::Gif,
        _ => return CachedImage::Failed,
    };
    match shale_core::decode_base64(data_base64) {
        Some(bytes) if !bytes.is_empty() => {
            CachedImage::Ready(Arc::new(Image::from_bytes(format, bytes)))
        }
        _ => CachedImage::Failed,
    }
}

impl ShaleRootView {
    fn cache_generated_image(&self, id: AttachmentId, image: CachedImage, cx: &mut App) {
        let evicted = self.generated_image_cache.borrow_mut().insert(id, image);
        if let Some(evicted) = evicted {
            evicted.remove_asset(cx);
        }
    }

    /// Returns the decoded image, starting a background decode on first use.
    fn generated_image(&self, att: &Attachment, cx: &mut Context<Self>) -> CachedImage {
        let cached = self.generated_image_cache.borrow_mut().get(att.id);
        if let Some(cached) = cached {
            return cached;
        }
        let Some(data) = att.data_base64.clone() else {
            return CachedImage::Failed;
        };
        let id = att.id;
        let mime_type = att.mime_type.clone();
        self.cache_generated_image(id, CachedImage::Loading, cx);
        let decode = cx
            .background_executor()
            .spawn(async move { decode_attachment(&mime_type, &data) });
        cx.spawn(async move |this, cx| {
            let image = decode.await;
            let _ = this.update(cx, |this, cx| {
                this.cache_generated_image(id, image, cx);
                cx.notify();
            });
        })
        .detach();
        CachedImage::Loading
    }

    /// Finds the attachments held by `owner`.
    fn image_owner_attachments(&self, owner: ImageOwner) -> Option<&[Attachment]> {
        match owner {
            ImageOwner::Message(message_id) => self
                .state
                .active_tree
                .as_ref()?
                .get(message_id)
                .filter(|msg| msg.role == Role::Assistant)
                .map(|msg| msg.attachments.as_slice()),
            ImageOwner::ArenaColumn(session_id, column) => self
                .state
                .arena_session
                .as_ref()
                .filter(|session| session.id == session_id)?
                .columns
                .get(column)
                .map(|col| col.attachments.as_slice()),
        }
    }

    /// Emits [`AppCommand::SaveImage`] so the engine writes the file.
    pub(crate) fn save_generated_image(&mut self, owner: ImageOwner, id: AttachmentId) {
        let attachment = self
            .image_owner_attachments(owner)
            .and_then(|list| list.iter().find(|att| att.id == id))
            .cloned();
        if let Some(attachment) = attachment {
            self.emit_command(AppCommand::SaveImage {
                attachment: Box::new(attachment),
            });
        }
    }

    /// Renders every image held by `owner`, or `None` when there is none.
    pub(crate) fn render_generated_images(
        &self,
        owner: ImageOwner,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let images: Vec<&Attachment> = self
            .image_owner_attachments(owner)?
            .iter()
            .filter(|att| att.kind == AttachmentKind::Image)
            .collect();
        if images.is_empty() {
            return None;
        }
        let p = ShalePalette::from_app(cx);
        let note = move |text: &'static str| {
            div()
                .text_size(px(12.))
                .text_color(p.muted_foreground)
                .child(text)
                .into_any_element()
        };
        let mut list = v_flex().w_full().min_w_0().gap(px(10.));
        for att in images {
            let id = att.id;
            let picture = match self.generated_image(att, cx) {
                CachedImage::Loading => note("Loading image…"),
                CachedImage::Failed => note("This image could not be displayed."),
                CachedImage::Ready(image) => img(image)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .with_fallback(move || note("This image could not be displayed."))
                    .into_any_element(),
            };
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("generated-image-{id}")))
                    .test_support()
                    .aria_label(format!("Generated image {}", att.name))
                    .w_full()
                    .max_w(px(560.))
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(IMAGE_BOX_HEIGHT))
                            .p(px(4.))
                            .items_center()
                            .justify_center()
                            .overflow_hidden()
                            .rounded(px(8.))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border_subtle)
                            .child(picture),
                    )
                    .child(
                        h_flex().child(
                            Button::new(SharedString::from(format!("save-image-{id}")))
                                .ghost()
                                .xsmall()
                                .label("Save image")
                                .tooltip("Save to the export folder")
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.save_generated_image(owner, id);
                                })),
                        ),
                    ),
            );
        }
        Some(list.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_and_evicts_the_least_recently_used_image() {
        let mut cache = GeneratedImageCache::default();
        let ready = || CachedImage::Ready(Arc::new(Image::empty()));
        let ids: Vec<AttachmentId> = (0..=MAX_CACHED_IMAGES)
            .map(|_| AttachmentId::new())
            .collect();
        for id in &ids[..MAX_CACHED_IMAGES] {
            assert!(cache.insert(*id, ready()).is_none());
        }
        assert!(cache.get(ids[0]).is_some());
        assert!(cache.insert(ids[MAX_CACHED_IMAGES], ready()).is_some());
        assert!(
            cache.get(ids[0]).is_some(),
            "recently used image was evicted"
        );
        assert!(cache.get(ids[1]).is_none());
    }

    #[test]
    fn only_raster_attachment_types_are_decoded() {
        assert!(matches!(
            decode_attachment("image/svg+xml", "PHN2Zy8+"),
            CachedImage::Failed
        ));
        assert!(matches!(
            decode_attachment("image/png", "%%%"),
            CachedImage::Failed
        ));
        assert!(matches!(
            decode_attachment("image/png", "iVBORw0KGgo="),
            CachedImage::Ready(_)
        ));
    }
}
