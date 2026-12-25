//! Native rendering of model-generated images in the chat timeline and the Arena.
//!
//! Images arrive as base64 attachments, some from imported chats, so the file is not
//! trusted. The background executor reads the size from the header, refuses more than
//! [`MAX_IMAGE_PIXELS`], decodes the first frame, and shrinks it to what the box can show.
//! GPUI's own decoder has no limit and keeps every frame, so it never sees the file. The
//! small result is kept in a cache. Each image sits in a box of fixed height, so a finished
//! decode never changes the height of a virtualized row.

use std::collections::{HashSet, VecDeque};
use std::io::Cursor;
use std::sync::{Arc, Mutex, PoisonError};

use crate::views::a11y::AccessRole;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, ObjectFit, RenderImage, SharedString, TestSupportExt as _, div, img,
    prelude::*, px,
};
use image::{DynamicImage, Frame, ImageDecoder as _, ImageFormat, ImageReader, RgbaImage};
use shale_core::{
    AppCommand, ArenaSessionId, Attachment, AttachmentId, AttachmentKind, MessageId, Role,
};

use shale_core::tree::MAX_IMAGE_PIXELS;

use crate::theme::{ShalePalette, UiFontScale};
use crate::views::ShaleRootView;

/// Images kept decoded at once. More than can be on screen in a four-column Arena
/// (four per column), so visible images never evict each other.
const MAX_CACHED_IMAGES: usize = 32;

/// Height of the image box in logical pixels.
const IMAGE_BOX_HEIGHT: f32 = 360.;

/// Width of the image box in logical pixels.
const IMAGE_BOX_WIDTH: f32 = 560.;

/// Largest picture kept in memory, in device pixels: the image box on a 3x display.
const MAX_SHOWN_SIZE: (u32, u32) = (1680, 1080);

/// Most bytes one picture may take while it is decoded: 16-bit RGBA at the pixel limit.
const MAX_DECODED_BYTES: u64 = MAX_IMAGE_PIXELS * 8;

/// Where a generated image is stored in the UI state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageOwner {
    Message(MessageId),
    ArenaColumn(ArenaSessionId, usize),
}

#[derive(Clone)]
enum CachedImage {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// Least-recently-used cache of decoded images; the front is the oldest entry.
#[derive(Default)]
pub(crate) struct GeneratedImageCache {
    entries: VecDeque<(AttachmentId, CachedImage)>,
    requested_blobs: HashSet<String>,
    waiting: Vec<(AttachmentId, String, String)>,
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
    fn insert(&mut self, id: AttachmentId, image: CachedImage) -> Option<Arc<RenderImage>> {
        self.entries.retain(|(key, _)| *key != id);
        if !matches!(image, CachedImage::Loading) {
            self.waiting.retain(|(waiting_id, _, _)| *waiting_id != id);
        }
        self.entries.push_back((id, image));
        if self.entries.len() <= MAX_CACHED_IMAGES {
            return None;
        }
        match self.entries.pop_front() {
            Some((_, CachedImage::Ready(image))) => Some(image),
            Some((evicted_id, CachedImage::Loading)) => {
                self.waiting
                    .retain(|(waiting_id, _, _)| *waiting_id != evicted_id);
                None
            }
            _ => None,
        }
    }

    pub(crate) fn clear_pending(&mut self) {
        self.requested_blobs.clear();
        let waiting_ids: HashSet<AttachmentId> =
            self.waiting.drain(..).map(|(id, _, _)| id).collect();
        if !waiting_ids.is_empty() {
            self.entries.retain(|(id, image)| {
                !(waiting_ids.contains(id) && matches!(image, CachedImage::Loading))
            });
        }
    }

    fn take_waiting(&mut self, sha256: &str) -> Vec<(AttachmentId, String)> {
        self.requested_blobs.remove(sha256);
        let mut ready = Vec::new();
        let mut keep = Vec::new();
        for (id, mime_type, waiting_sha) in std::mem::take(&mut self.waiting) {
            if waiting_sha == sha256 {
                ready.push((id, mime_type));
            } else {
                keep.push((id, mime_type, waiting_sha));
            }
        }
        self.waiting = keep;
        ready
    }
}

fn decode_attachment(mime_type: &str, data_base64: &str) -> CachedImage {
    // The type is one of the four accepted for attachments. SVG in particular is not
    // drawn, because an imported chat could carry any markup.
    let format = match mime_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::WebP,
        "image/gif" => ImageFormat::Gif,
        _ => return CachedImage::Failed,
    };
    shale_core::decode_base64(data_base64)
        .and_then(|bytes| decode_picture(&bytes, format))
        .map_or(CachedImage::Failed, |picture| {
            CachedImage::Ready(Arc::new(RenderImage::new(vec![Frame::new(picture)])))
        })
}

/// Decodes the first frame of an image file, shrunk to [`MAX_SHOWN_SIZE`], in the BGRA
/// order that GPUI draws. Returns `None` for a damaged file and for one whose header
/// declares too many pixels, which is refused before any pixel is decoded.
fn decode_picture(bytes: &[u8], format: ImageFormat) -> Option<RgbaImage> {
    // One at a time: several large pictures can become visible together.
    static DECODING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = DECODING.lock().unwrap_or_else(PoisonError::into_inner);

    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
        || decoder.total_bytes() > MAX_DECODED_BYTES
    {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    let (max_width, max_height) = MAX_SHOWN_SIZE;
    if width > max_width || height > max_height {
        picture = picture.thumbnail(max_width, max_height);
    }
    picture.apply_orientation(orientation);
    let mut pixels = picture.into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(pixels)
}

impl ShaleRootView {
    fn cache_generated_image(&self, id: AttachmentId, image: CachedImage, cx: &mut App) {
        let evicted = self.generated_image_cache.borrow_mut().insert(id, image);
        if let Some(evicted) = evicted {
            cx.drop_image(evicted, None);
        }
    }

    fn start_generated_image_decode(
        &self,
        id: AttachmentId,
        mime_type: String,
        data: String,
        cx: &mut Context<Self>,
    ) {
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
    }

    pub(crate) fn on_generated_image_blob_loaded(
        &self,
        sha256: &str,
        data_base64: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let waiting = self.generated_image_cache.borrow_mut().take_waiting(sha256);
        let matched = !waiting.is_empty();
        for (id, mime_type) in waiting {
            match data_base64 {
                Some(data) => {
                    self.start_generated_image_decode(id, mime_type, data.to_owned(), cx);
                }
                None => self.cache_generated_image(id, CachedImage::Failed, cx),
            }
        }
        matched
    }

    /// Returns the decoded image, starting a background decode on first use.
    fn generated_image(&self, att: &Attachment, cx: &mut Context<Self>) -> CachedImage {
        let cached = self.generated_image_cache.borrow_mut().get(att.id);
        if let Some(cached) = cached {
            return cached;
        }
        let id = att.id;
        let mime_type = att.mime_type.clone();
        if let Some(data) = att.data_base64.clone() {
            self.cache_generated_image(id, CachedImage::Loading, cx);
            self.start_generated_image_decode(id, mime_type, data, cx);
            return CachedImage::Loading;
        }
        let Some(sha256) = att.blob_sha256.clone().filter(|sha| !sha.trim().is_empty()) else {
            return CachedImage::Failed;
        };
        let should_request = {
            let mut cache = self.generated_image_cache.borrow_mut();
            let evicted = cache.insert(id, CachedImage::Loading);
            if let Some(evicted) = evicted {
                cx.drop_image(evicted, None);
            }
            cache.waiting.retain(|(waiting_id, _, _)| *waiting_id != id);
            cache.waiting.push((id, mime_type, sha256.clone()));
            cache.requested_blobs.insert(sha256.clone())
        };
        if should_request {
            (self.on_command)(AppCommand::LoadAttachmentBlob { sha256 });
        }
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
        let ui = UiFontScale::from_app(cx);
        let note = move |text: &'static str| {
            div()
                .text_size(ui.px(12.))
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
                    .into_any_element(),
            };
            list = list.child(
                v_flex()
                    .id(SharedString::from(format!("generated-image-{id}")))
                    .test_support()
                    .role(AccessRole::Image)
                    .aria_label(format!("Generated image {}", att.name))
                    .w_full()
                    .max_w(px(IMAGE_BOX_WIDTH))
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
        let ready = || CachedImage::Ready(Arc::new(RenderImage::new(Vec::new())));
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
    }

    /// Encodes a plain picture of the given size.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut file, ImageFormat::Png)
            .expect("encode");
        file.into_inner()
    }

    #[test]
    fn pictures_are_shrunk_to_the_box_and_keep_their_colors() {
        let shown = decode_picture(&png(3360, 400), ImageFormat::Png).expect("picture");
        assert_eq!(shown.dimensions(), (1680, 200));
        assert_eq!(shown.get_pixel(5, 5).0, [30, 20, 10, 255], "BGRA");
        let small = decode_picture(&png(4, 2), ImageFormat::Png).expect("picture");
        assert_eq!(small.dimensions(), (4, 2));
    }

    #[test]
    fn a_small_file_with_huge_dimensions_is_not_decoded() {
        // 68 bytes that declare 65,000 x 65,000 pixels, or 17 GB when drawn.
        const HUGE: &str = "iVBORw0KGgoAAAANSUhEUgAA/egAAP3oAQAAAACKLOSnAAAACElEQVR4nAMAAAAAAUgGidIAAAAASUVORK5CYII=";
        let bytes = shale_core::decode_base64(HUGE).expect("base64");
        let declared = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Png)
            .into_dimensions()
            .expect("the header itself is valid");
        assert_eq!(declared, (65_000, 65_000));
        assert!(matches!(
            decode_attachment("image/png", HUGE),
            CachedImage::Failed
        ));
    }

    #[test]
    fn only_the_first_frame_of_an_animation_is_kept() {
        let mut file = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut file);
            let frame = |shade| {
                Frame::new(RgbaImage::from_pixel(
                    3,
                    2,
                    image::Rgba([shade, shade, shade, 255]),
                ))
            };
            encoder
                .encode_frames([frame(0), frame(255)])
                .expect("encode");
        }
        let base64 = shale_core::encode_base64(&file);
        let CachedImage::Ready(image) = decode_attachment("image/gif", &base64) else {
            panic!("the first frame should be shown");
        };
        assert_eq!(image.frame_count(), 1);
        assert_eq!(image.as_bytes(0).expect("frame")[..4], [0, 0, 0, 255]);
    }
}
