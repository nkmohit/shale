//! Attachments of sent messages, and pictures of image attachments.
//!
//! Attachment bytes can come from an imported or damaged conversation, so nothing about them
//! is trusted: the format is read from the data, sizes are checked before pixels are
//! allocated, and data that cannot be decoded leaves an icon in place of the picture.
//! Decoding runs on the background executor, one image at a time, and only the reduced
//! picture is kept. Pictures sit in boxes of fixed size, so a finished decode never changes
//! the height of a virtualized row.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Entity, FontWeight, ObjectFit, RenderImage, Role,
    SharedString, TestSupportExt as _, Window, div, img, prelude::*, px,
};
use image::metadata::Orientation;
use image::{DynamicImage, Frame, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, MessageId, decode_base64, estimate_attachment_tokens,
};

use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, format_bytes, format_number, text_tooltip,
};
use crate::views::composer::{AttachmentPreviewFingerprint, cached_attachment_preview_body};
use crate::views::{ShaleRootView, keyed_focus_handle};

/// Largest base64 payload that is decoded: 20 MiB of image data, the attachment limit.
const MAX_ENCODED_BYTES: usize = 28 * 1024 * 1024;
/// Largest side of an image that is decoded.
const MAX_SOURCE_SIDE: u32 = 16_384;
/// Largest pixel buffer of an image that is decoded. A small file can announce any size.
const MAX_SOURCE_PIXEL_BYTES: u64 = 256 * 1024 * 1024;
/// Token estimates kept. They need the text of an attachment, so not every frame computes them.
const MAX_CACHED_TOKEN_ESTIMATES: usize = 512;

/// Size class of a decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PictureSize {
    /// Small picture on an attachment chip.
    Thumbnail,
    /// Picture of an opened attachment.
    Preview,
}

impl PictureSize {
    /// Largest width and height in pixels, for a display with two pixels per logical pixel.
    const fn bounds(self) -> (u32, u32) {
        match self {
            Self::Thumbnail => (320, 192),
            Self::Preview => (1440, 720),
        }
    }

    /// Most pictures kept, which bounds memory to 16 MB for each class.
    const fn cache_capacity(self) -> usize {
        match self {
            Self::Thumbnail => 64,
            Self::Preview => 4,
        }
    }
}

type AttachmentKey = (AttachmentId, AttachmentPreviewFingerprint);
type PictureKey = (AttachmentKey, PictureSize);

/// What to draw for an image attachment.
#[derive(Clone)]
pub(crate) enum Picture {
    Loading,
    Ready(Arc<RenderImage>),
    /// The data is missing, damaged, too large, or no supported image.
    Unavailable,
}

struct PictureEntry {
    key: PictureKey,
    picture: Picture,
    /// Render pass in which the picture was last on screen.
    last_seen: u64,
}

/// Decoded pictures and token estimates of attachments.
#[derive(Default)]
pub(crate) struct AttachmentCache {
    pictures: Vec<PictureEntry>,
    token_estimates: HashMap<AttachmentKey, usize>,
    /// Evicted pictures whose GPU textures must still be released.
    evicted: Vec<Arc<RenderImage>>,
    decoding: bool,
    render_pass: u64,
}

/// An image that is to be decoded on the background executor.
pub(crate) struct DecodeJob {
    key: PictureKey,
    data_base64: String,
}

impl AttachmentCache {
    /// Marks the start of a root render, so that eviction can spare pictures on screen.
    /// Evicting those would decode them again in every frame.
    pub(crate) fn begin_render(&mut self) {
        self.render_pass += 1;
    }

    fn tokens(&mut self, key: AttachmentKey, att: &Attachment) -> usize {
        if let Some(tokens) = self.token_estimates.get(&key) {
            return *tokens;
        }
        if self.token_estimates.len() >= MAX_CACHED_TOKEN_ESTIMATES {
            self.token_estimates.clear();
        }
        let tokens = estimate_attachment_tokens(att);
        self.token_estimates.insert(key, tokens);
        tokens
    }

    /// Returns the picture of `att` and, if it must be decoded first, the job for that. The
    /// caller must start the job. While a job runs no other one is handed out: each finished
    /// decode renders again, and then the next picture that is still on screen gets its turn.
    pub(crate) fn picture(
        &mut self,
        att: &Attachment,
        size: PictureSize,
    ) -> (Picture, Option<DecodeJob>) {
        let key = ((att.id, AttachmentPreviewFingerprint::compute(att)), size);
        let render_pass = self.render_pass;
        if let Some(entry) = self.pictures.iter_mut().find(|entry| entry.key == key) {
            entry.last_seen = render_pass;
            return (entry.picture.clone(), None);
        }
        let Some(data) = att
            .data_base64
            .as_ref()
            .filter(|data| !data.is_empty() && data.len() <= MAX_ENCODED_BYTES)
        else {
            return (Picture::Unavailable, None);
        };
        if self.decoding {
            return (Picture::Loading, None);
        }
        if !self.make_room(size) {
            return (Picture::Unavailable, None);
        }
        self.decoding = true;
        self.pictures.push(PictureEntry {
            key,
            picture: Picture::Loading,
            last_seen: render_pass,
        });
        let job = DecodeJob {
            key,
            data_base64: data.clone(),
        };
        (Picture::Loading, Some(job))
    }

    /// Makes room for one more picture of `size`. Returns `false` if all of them are on screen.
    fn make_room(&mut self, size: PictureSize) -> bool {
        let count = self.pictures.iter().filter(|e| e.key.1 == size).count();
        if count < size.cache_capacity() {
            return true;
        }
        // Rows render in turn, so one that was drawn in the previous pass may still follow.
        let oldest = self
            .pictures
            .iter()
            .enumerate()
            .filter(|(_, e)| e.key.1 == size && e.last_seen + 1 < self.render_pass)
            .min_by_key(|(_, e)| e.last_seen)
            .map(|(index, _)| index);
        let Some(index) = oldest else {
            return false;
        };
        if let Picture::Ready(image) = self.pictures.swap_remove(index).picture {
            self.evicted.push(image);
        }
        true
    }

    fn finish(&mut self, key: PictureKey, picture: Picture) {
        self.decoding = false;
        if let Some(entry) = self.pictures.iter_mut().find(|entry| entry.key == key) {
            entry.picture = picture;
        } else if let Picture::Ready(image) = picture {
            self.evicted.push(image);
        }
    }

    /// Forgets everything, and returns the pictures whose GPU textures must be released. A
    /// decode that still runs stays the only one until it ends, and its picture is dropped.
    pub(crate) fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        self.token_estimates.clear();
        for entry in self.pictures.drain(..) {
            if let Picture::Ready(image) = entry.picture {
                self.evicted.push(image);
            }
        }
        std::mem::take(&mut self.evicted)
    }

    /// Number of pictures that are decoded.
    pub(crate) fn ready_count(&self) -> usize {
        self.pictures
            .iter()
            .filter(|entry| matches!(entry.picture, Picture::Ready(_)))
            .count()
    }
}

/// Decodes an image and reduces it to `size`. Runs on the background executor.
fn decode_picture(data_base64: &str, size: PictureSize) -> Option<RenderImage> {
    let bytes = decode_base64(data_base64)?;
    let format = image::guess_format(&bytes).ok().filter(|format| {
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
        )
    })?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_SOURCE_PIXEL_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    // Not every decoder applies the allocation limit itself.
    if width == 0 || height == 0 || decoder.total_bytes() > MAX_SOURCE_PIXEL_BYTES {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // Only the first frame of an animation is read.
    let mut image = DynamicImage::from_decoder(decoder).ok()?;

    let (max_width, max_height) = match (size.bounds(), orientation) {
        (
            (width, height),
            Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH,
        ) => (height, width),
        (bounds, _) => bounds,
    };
    if width > max_width || height > max_height {
        image = image.thumbnail(max_width, max_height);
    }
    image.apply_orientation(orientation);
    let mut pixels = image.into_rgba8();
    // GPUI textures are BGRA.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(RenderImage::new(vec![Frame::new(pixels)]))
}

/// Starts `job` and shows its picture when it is done.
pub(crate) fn start_decode(view: &Entity<ShaleRootView>, job: DecodeJob, cx: &mut App) {
    let DecodeJob { key, data_base64 } = job;
    let decoded = cx.background_spawn(async move { decode_picture(&data_base64, key.1) });
    let view = view.downgrade();
    cx.spawn(async move |cx| {
        let picture = decoded.await.map_or(Picture::Unavailable, |image| {
            Picture::Ready(Arc::new(image))
        });
        // The window may have closed in the meantime.
        let _ = view.update(cx, |this, cx| {
            let cache = this.attachment_cache.get_mut();
            cache.finish(key, picture);
            for image in std::mem::take(&mut cache.evicted) {
                cx.drop_image(image, None);
            }
            cx.notify();
        });
    })
    .detach();
}

/// Icon that stands for the kind of an attachment.
pub(crate) fn attachment_icon(att: &Attachment) -> IconName {
    match att.kind {
        AttachmentKind::Image => IconName::Palette,
        AttachmentKind::TextSnippet => {
            if att
                .path
                .as_deref()
                .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
            {
                IconName::Globe
            } else {
                IconName::SquareTerminal
            }
        }
        AttachmentKind::File => IconName::FileText,
    }
}

/// Draws a picture that fills its parent, or an icon while there is none. Screen readers
/// announce it as an image called after the attachment `name`.
pub(crate) fn render_picture(
    id: String,
    name: &str,
    picture: Picture,
    p: ShalePalette,
) -> AnyElement {
    let label = match picture {
        Picture::Ready(_) => format!("Picture of {name}"),
        Picture::Loading => format!("Picture of {name}, loading"),
        Picture::Unavailable => format!("Picture of {name}, not available"),
    };
    let content = match picture {
        Picture::Ready(image) => img(image)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        Picture::Loading | Picture::Unavailable => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Palette)
                    .small()
                    .text_color(p.muted_foreground),
            )
            .into_any_element(),
    };
    div()
        .id(SharedString::from(id))
        .test_support()
        .role(Role::Image)
        .aria_label(label)
        .size_full()
        .child(content)
        .into_any_element()
}

/// What the attachment strip of a message shows, gathered while the message is borrowed.
pub(crate) struct AttachmentStrip {
    chips: Vec<AttachmentChip>,
    opened: Option<OpenedAttachment>,
    job: Option<DecodeJob>,
}

struct AttachmentChip {
    name: SharedString,
    details: String,
    icon: IconName,
    /// Set for image attachments.
    picture: Option<Picture>,
}

struct OpenedAttachment {
    index: usize,
    name: SharedString,
    text: SharedString,
    picture: Option<Picture>,
}

impl ShaleRootView {
    /// Gathers the attachment strip of a sent message, or `None` if it has no attachments.
    pub(crate) fn attachment_strip(
        &self,
        message_id: MessageId,
        attachments: &[Attachment],
    ) -> Option<AttachmentStrip> {
        if attachments.is_empty() {
            return None;
        }
        let mut cache = self.attachment_cache.borrow_mut();
        let mut job = None;
        let opened_index = self
            .state
            .opened_message_attachment
            .filter(|(id, _)| *id == message_id)
            .map(|(_, index)| index);
        // The opened picture is decoded first.
        let opened = opened_index.and_then(|index| {
            let att = attachments.get(index)?;
            let picture = (att.kind == AttachmentKind::Image).then(|| {
                let (picture, next) = cache.picture(att, PictureSize::Preview);
                job = next;
                picture
            });
            Some(OpenedAttachment {
                index,
                name: display_name(att),
                text: cached_attachment_preview_body(&self.composer_attachment_preview_cache, att),
                picture,
            })
        });
        let chips = attachments
            .iter()
            .map(|att| {
                let picture = (att.kind == AttachmentKind::Image).then(|| {
                    let (picture, next) = cache.picture(att, PictureSize::Thumbnail);
                    job = job.take().or(next);
                    picture
                });
                let key = (att.id, AttachmentPreviewFingerprint::compute(att));
                AttachmentChip {
                    name: display_name(att),
                    details: if att.is_pdf() {
                        format!("{} · PDF", format_bytes(att.size_bytes))
                    } else {
                        format!(
                            "{} · ~{} tok",
                            format_bytes(att.size_bytes),
                            format_number(cache.tokens(key, att) as u64)
                        )
                    },
                    icon: attachment_icon(att),
                    picture,
                }
            })
            .collect();
        Some(AttachmentStrip { chips, opened, job })
    }

    /// Opens the preview of one attachment of a sent message, or closes it if it is open.
    fn toggle_message_attachment(
        &mut self,
        message_id: MessageId,
        index: usize,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let target = Some((message_id, index));
        let previous = self.state.opened_message_attachment;
        self.state.opened_message_attachment = target.filter(|_| previous != target);
        // Only one preview is open, so the row of the previous one can shrink.
        let changed = [Some(message_id), previous.map(|(id, _)| id)];
        for row in changed
            .into_iter()
            .flatten()
            .filter_map(|id| self.state.active_row_index(id))
        {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(row..row + 1, cx));
        }
        cx.notify();
    }
}

/// Name on one line: imported names can contain line breaks and other control characters.
fn display_name(att: &Attachment) -> SharedString {
    let name: String = att
        .name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let name = name.trim();
    if name.is_empty() {
        SharedString::new_static("Attachment")
    } else {
        SharedString::from(name.to_owned())
    }
}

/// The attachments of one sent message.
pub(crate) struct AttachmentStripProps<'a> {
    pub(crate) message_id: MessageId,
    pub(crate) row_ix: usize,
    pub(crate) strip: AttachmentStrip,
    pub(crate) mono: &'a SharedString,
    pub(crate) p: ShalePalette,
}

/// Renders the attachments under a sent message and starts a pending decode.
pub(crate) fn render_attachment_strip(
    view: &Entity<ShaleRootView>,
    props: AttachmentStripProps<'_>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let AttachmentStripProps {
        message_id,
        row_ix,
        strip,
        mono,
        p,
    } = props;

    if let Some(job) = strip.job {
        start_decode(view, job, cx);
    }
    let ui = UiFontScale::from_app(cx);
    let opened_index = strip.opened.as_ref().map(|opened| opened.index);
    let mut chips = h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_end()
        .gap(px(6.));
    for (index, chip) in strip.chips.into_iter().enumerate() {
        let is_open = opened_index == Some(index);
        let focus = keyed_focus_handle(
            SharedString::from(format!("focus-msg-att-{message_id}-{index}")),
            window,
            cx,
        );
        let view = view.clone();
        let label = format!("{}, {}", chip.name, chip.details);
        let name = chip.name.clone();
        let caption = h_flex()
            .min_w_0()
            .gap(px(6.))
            .items_center()
            .child(
                Icon::new(chip.icon)
                    .xsmall()
                    .flex_shrink_0()
                    .text_color(if is_open {
                        p.primary
                    } else {
                        p.muted_foreground
                    }),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(ui.px(12.))
                    .text_color(p.foreground)
                    .child(chip.name),
            );
        let details = div()
            .flex_shrink_0()
            .text_size(ui.px(11.))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(chip.details);
        let base = div()
            .id(SharedString::from(format!("msg-att-{row_ix}-{index}")))
            .test_support()
            .role(Role::Button)
            .aria_label(label)
            .aria_expanded(is_open)
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .cursor_pointer()
            .max_w_full()
            .min_w_0()
            .rounded(px(6.))
            .bg(if is_open {
                p.primary.opacity(0.12)
            } else {
                p.elevated
            })
            .border_1()
            .border_color(if is_open {
                p.primary.opacity(0.45)
            } else {
                p.border_subtle
            })
            .hover(|s| s.border_color(p.primary.opacity(0.65)))
            .shale_focus_ring(p)
            .tooltip(text_tooltip(if is_open {
                "Hide preview"
            } else {
                "Show preview"
            }))
            .on_click(move |_, _, cx| {
                view.update(cx, |this, cx| {
                    this.toggle_message_attachment(message_id, index, cx);
                });
            });
        chips = chips.child(match chip.picture {
            Some(picture) => base
                .w(px(174.))
                .p(px(6.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .w_full()
                        .h(px(96.))
                        .overflow_hidden()
                        .rounded(px(4.))
                        .bg(p.muted)
                        .child(render_picture(
                            format!("msg-att-picture-{row_ix}-{index}"),
                            &name,
                            picture,
                            p,
                        )),
                )
                .child(caption)
                .child(details),
            None => base
                .h(ui.px(26.))
                .px(px(8.))
                .flex()
                .items_center()
                .gap(px(6.))
                .child(caption)
                .child(details),
        });
    }

    v_flex()
        .id(SharedString::from(format!("msg-attachments-{row_ix}")))
        .test_support()
        .w_full()
        .min_w_0()
        .gap(px(6.))
        .child(chips)
        .when_some(strip.opened, |this, opened| {
            this.child(
                v_flex()
                    .id(SharedString::from(format!("msg-att-preview-{row_ix}")))
                    .test_support()
                    .role(Role::Group)
                    .aria_label(format!("Preview of {}", opened.name))
                    .w_full()
                    .min_w_0()
                    .p(px(8.))
                    .gap(px(6.))
                    .rounded(px(6.))
                    .bg(p.background)
                    .border_1()
                    .border_color(p.border_subtle)
                    .child(
                        div()
                            .text_size(ui.px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted_foreground)
                            .child(opened.name.clone()),
                    )
                    .when_some(opened.picture, |this, picture| {
                        this.child(div().w_full().h(px(360.)).overflow_hidden().child(
                            render_picture(
                                format!("msg-att-preview-picture-{row_ix}"),
                                &opened.name,
                                picture,
                                p,
                            ),
                        ))
                    })
                    .child(
                        div()
                            .text_size(ui.px(11.5))
                            .font_family(mono.clone())
                            .text_color(p.foreground)
                            .child(opened.text),
                    ),
            )
        })
        .into_any_element()
}

/// Returns the picture of a composer attachment and starts its decode if needed.
pub(crate) fn composer_picture(
    cache: &RefCell<AttachmentCache>,
    att: &Attachment,
    size: PictureSize,
    view: &Entity<ShaleRootView>,
    cx: &mut App,
) -> Picture {
    let (picture, job) = cache.borrow_mut().picture(att, size);
    if let Some(job) = job {
        start_decode(view, job, cx);
    }
    picture
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_core::encode_base64;

    fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).expect("encode");
        bytes.into_inner()
    }

    fn picture(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([250, 20, 10]),
        ))
    }

    fn attachment(data: &[u8]) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            name: "shot.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: data.len() as u64,
            path: None,
            data_base64: Some(encode_base64(data)),
        }
    }

    fn ready() -> Picture {
        Picture::Ready(Arc::new(RenderImage::new(Vec::new())))
    }

    #[test]
    fn supported_formats_are_reduced_to_their_bounds_and_never_enlarged() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::WebP,
            ImageFormat::Gif,
        ] {
            let data = encode_base64(&encoded(&picture(1000, 500), format));
            let small = decode_picture(&data, PictureSize::Thumbnail).expect("thumbnail");
            assert_eq!(small.size(0).map(|v| v.0), gpui_kit::size(320, 160));
            assert_eq!(small.frame_count(), 1);
            let large = decode_picture(&data, PictureSize::Preview).expect("preview");
            assert_eq!(large.size(0).map(|v| v.0), gpui_kit::size(1000, 500));
            let blue_green_red = small.as_bytes(0).expect("pixels");
            assert!(
                blue_green_red[0] < 60 && blue_green_red[2] > 200,
                "{format:?}"
            );
        }
    }

    #[test]
    fn damaged_and_unsupported_data_gives_no_picture() {
        let png = encoded(&picture(64, 64), ImageFormat::Png);
        // GIF headers have no checksum, so a small file can announce any canvas: one is too
        // wide, the other fits the side limit but needs 1 GB.
        let huge_gif = |side: u16| {
            let mut gif = encoded(&picture(64, 64), ImageFormat::Gif);
            gif[6..8].copy_from_slice(&side.to_le_bytes());
            gif[8..10].copy_from_slice(&side.to_le_bytes());
            gif
        };
        let cases = [
            Vec::new(),
            b"not an image".to_vec(),
            b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            png[..8].to_vec(),
            png[..40].to_vec(),
            huge_gif(60_000),
            huge_gif(16_000),
        ];
        for data in cases {
            assert!(decode_picture(&encode_base64(&data), PictureSize::Thumbnail).is_none());
        }
        assert!(decode_picture("%%%", PictureSize::Thumbnail).is_none());
        for format in [ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Gif] {
            let whole = encoded(&picture(64, 64), format);
            for cut in 0..whole.len() {
                let _ = decode_picture(&encode_base64(&whole[..cut]), PictureSize::Thumbnail);
            }
        }
    }

    #[test]
    fn one_image_is_decoded_at_a_time_and_failures_are_not_repeated() {
        let mut cache = AttachmentCache::default();
        let (first, second) = (attachment(b"a"), attachment(b"b"));
        cache.begin_render();
        let (_, job) = cache.picture(&first, PictureSize::Thumbnail);
        let key = job.expect("first decode starts").key;
        assert!(cache.picture(&second, PictureSize::Thumbnail).1.is_none());
        cache.finish(key, Picture::Unavailable);
        assert!(cache.picture(&first, PictureSize::Thumbnail).1.is_none());
        assert!(cache.picture(&second, PictureSize::Thumbnail).1.is_some());
        let mut missing = attachment(b"c");
        missing.data_base64 = None;
        assert!(matches!(
            cache.picture(&missing, PictureSize::Thumbnail),
            (Picture::Unavailable, None)
        ));
    }

    #[test]
    fn pictures_are_bounded_and_those_on_screen_are_kept() {
        let mut cache = AttachmentCache::default();
        let capacity = PictureSize::Thumbnail.cache_capacity();
        let shown: Vec<Attachment> = (0..=capacity).map(|_| attachment(b"x")).collect();
        cache.begin_render();
        for att in &shown[..capacity] {
            let (_, job) = cache.picture(att, PictureSize::Thumbnail);
            cache.finish(job.expect("decode starts").key, ready());
        }
        assert_eq!(cache.ready_count(), capacity);
        // All are on screen: the extra image keeps its icon instead of displacing one.
        assert!(matches!(
            cache.picture(&shown[capacity], PictureSize::Thumbnail),
            (Picture::Unavailable, None)
        ));

        // The first one stays on screen while the others scroll away.
        for _ in 0..3 {
            cache.begin_render();
            assert!(cache.picture(&shown[0], PictureSize::Thumbnail).1.is_none());
        }
        let (_, job) = cache.picture(&shown[capacity], PictureSize::Thumbnail);
        cache.finish(job.expect("decode starts").key, ready());
        assert_eq!(cache.ready_count(), capacity);
        assert_eq!(cache.evicted.len(), 1);
        assert!(matches!(
            cache.picture(&shown[0], PictureSize::Thumbnail).0,
            Picture::Ready(_)
        ));
    }

    #[test]
    fn a_cleared_cache_releases_its_pictures_and_drops_a_late_one() {
        let mut cache = AttachmentCache::default();
        let (first, second) = (attachment(b"x"), attachment(b"y"));
        let (_, job) = cache.picture(&first, PictureSize::Thumbnail);
        cache.finish(job.expect("decode starts").key, ready());
        let (_, running) = cache.picture(&second, PictureSize::Thumbnail);

        assert_eq!(cache.clear().len(), 1);
        assert_eq!(cache.ready_count(), 0);
        assert!(cache.picture(&first, PictureSize::Thumbnail).1.is_none());
        cache.finish(running.expect("decode starts").key, ready());
        assert_eq!((cache.ready_count(), cache.evicted.len()), (0, 1));
        assert!(cache.picture(&first, PictureSize::Thumbnail).1.is_some());
    }
}
