//! Inline display of images returned by MCP tools.
//!
//! Image bytes come from untrusted servers or from a stored conversation, so
//! they are checked again before decoding. A file of a few kilobytes can unpack
//! to more than a hundred megabytes, so images are decoded one at a time on the
//! background executor, and only a copy scaled down to the tile is kept. Tiles have a fixed size computed from the recorded
//! dimensions, which keeps virtualized row heights stable while images load.

use std::io::Cursor;
use std::sync::Arc;

use crate::views::a11y::AccessRole;
use gpui_kit::{
    App, AppContext as _, Context, Entity, ImageSource, InteractiveElement as _, IntoElement,
    ObjectFit, ParentElement as _, Pixels, RenderImage, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, TestSupportExt as _, div, img,
    px, size,
};
use image::metadata::Orientation;
use image::{DynamicImage, Frame, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use shale_core::{MAX_IMAGE_PIXELS, MAX_TOOL_IMAGES_PER_CALL, ToolCallId, ToolImage};

use crate::theme::{ShalePalette, UiFontScale};
use crate::views::ShaleRootView;

/// Decoded pixels kept for images that are no longer on screen (128 MB of RGBA).
const MAX_CACHED_PIXELS: u64 = 32_000_000;

/// Largest pixel buffer of a full-size image, at four bytes per pixel.
const MAX_DECODED_BYTES: u64 = MAX_IMAGE_PIXELS * 4;

/// Most images shown for one message, which is one row of the thread and therefore
/// on screen as a whole. All of them together fit in [`MAX_CACHED_PIXELS`].
const MAX_TILES_PER_MESSAGE: usize = 32;

/// Pixels kept per logical pixel of a tile, for displays with a scale factor of 2.
const TILE_RESOLUTION: f32 = 2.;

/// Largest tile an image is scaled down to fit.
const MAX_TILE_WIDTH: f32 = 480.;
const MAX_TILE_HEIGHT: f32 = 320.;

/// Smallest tile side, so a 1x1 image or an extreme aspect ratio stays visible.
const MIN_TILE_SIDE: f32 = 24.;

/// Identifies one image: its tool call and position within the output.
pub(crate) type ToolImageKey = (ToolCallId, usize);

#[derive(Clone)]
enum ToolImageState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed(SharedString),
}

struct Entry {
    key: ToolImageKey,
    state: ToolImageState,
    pixels: u64,
    /// Root render pass in which the image was last on screen.
    last_seen: u64,
}

/// Decoded tool images for the thread, least recently shown first out.
#[derive(Default)]
pub(crate) struct ToolImageCache {
    entries: Vec<Entry>,
    render_pass: u64,
    is_decoding: bool,
}

impl ToolImageCache {
    /// Marks the start of a root render, so eviction can tell which images are
    /// still on screen. Evicting a visible one would decode it again forever.
    pub(crate) fn begin_render(&mut self) {
        self.render_pass = self.render_pass.wrapping_add(1);
    }

    /// Returns the image state, or `None` after recording it as loading, in
    /// which case the caller starts the decode.
    ///
    /// While another image is being decoded, a new one is only reported as loading.
    /// The render that follows the end of that decode asks for it again.
    fn lookup(&mut self, key: ToolImageKey) -> Option<ToolImageState> {
        let last_seen = self.render_pass;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.last_seen = last_seen;
            return Some(entry.state.clone());
        }
        if self.is_decoding {
            return Some(ToolImageState::Loading);
        }
        self.is_decoding = true;
        self.entries.push(Entry {
            key,
            state: ToolImageState::Loading,
            pixels: 0,
            last_seen,
        });
        None
    }

    /// Stores a finished decode and returns images evicted to stay in budget.
    fn finish(
        &mut self,
        key: ToolImageKey,
        result: Result<DecodedImage, SharedString>,
    ) -> Vec<Arc<RenderImage>> {
        self.is_decoding = false;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            match result {
                Ok(decoded) => {
                    entry.pixels = decoded.pixels;
                    entry.state = ToolImageState::Ready(decoded.image);
                }
                Err(reason) => entry.state = ToolImageState::Failed(reason),
            }
        }

        let mut total: u64 = self.entries.iter().map(|entry| entry.pixels).sum();
        let mut evicted = Vec::new();
        while total > MAX_CACHED_PIXELS {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.pixels > 0 && entry.last_seen != self.render_pass)
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(index, _)| index);
            let Some(index) = oldest else {
                break;
            };
            let entry = self.entries.remove(index);
            total -= entry.pixels;
            if let ToolImageState::Ready(image) = entry.state {
                evicted.push(image);
            }
        }
        evicted
    }

    /// Number of images decoded and ready to paint.
    pub(crate) fn ready_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.state, ToolImageState::Ready(_)))
            .count()
    }
}

struct DecodedImage {
    image: Arc<RenderImage>,
    pixels: u64,
}

/// Scales `width` x `height` down to at most `max_width` x `max_height`.
fn fit_within(width: u32, height: u32, max_width: f32, max_height: f32) -> (f32, f32) {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (max_width / width).min(max_height / height).min(1.);
    (width * scale, height * scale)
}

/// Checks an image and decodes it to the size of its tile. Runs on the background
/// executor.
///
/// Of an animation, only the first frame is decoded. Models see no other frame either.
fn decode(image: &ToolImage) -> Result<DecodedImage, SharedString> {
    let damaged = |_| SharedString::from("the image data is damaged");
    // This also checks the size that the header announces.
    let (bytes, info) = image.verify().map_err(|err| err.to_string())?;
    let format = ImageFormat::from_mime_type(info.mime_type).ok_or("unsupported format")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    // Reads only the header.
    let mut decoder = reader.into_decoder().map_err(damaged)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
        || decoder.total_bytes() > MAX_DECODED_BYTES
    {
        return Err("it is too large to preview".into());
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let full_size = DynamicImage::from_decoder(decoder).map_err(damaged)?;

    let (max_width, max_height) = (
        MAX_TILE_WIDTH * TILE_RESOLUTION,
        MAX_TILE_HEIGHT * TILE_RESOLUTION,
    );
    let (preview_width, preview_height) = fit_within(width, height, max_width, max_height);
    let (preview_width, preview_height) = (
        (preview_width.round() as u32).max(1),
        (preview_height.round() as u32).max(1),
    );
    let mut preview = if (preview_width, preview_height) == (width, height) {
        full_size
    } else {
        // Averages blocks of pixels, so it needs no memory besides the result.
        full_size.thumbnail_exact(preview_width, preview_height)
    };
    preview.apply_orientation(orientation);
    let mut pixels = preview.into_rgba8();
    // GPUI expects BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(DecodedImage {
        pixels: u64::from(preview_width) * u64::from(preview_height),
        image: Arc::new(RenderImage::new(vec![Frame::new(pixels)])),
    })
}

/// How many images to show for each tool call of a message, given how many each has.
///
/// Imported conversations can hold any number. The newest calls come first.
pub(crate) fn shown_image_counts(image_counts: &[usize]) -> Vec<usize> {
    let mut remaining = MAX_TILES_PER_MESSAGE;
    let mut shown: Vec<usize> = image_counts
        .iter()
        .rev()
        .map(|&count| {
            let shown = count.min(MAX_TOOL_IMAGES_PER_CALL).min(remaining);
            remaining -= shown;
            shown
        })
        .collect();
    shown.reverse();
    shown
}

impl ShaleRootView {
    fn finish_tool_image(
        &mut self,
        key: ToolImageKey,
        result: Result<DecodedImage, SharedString>,
        cx: &mut Context<Self>,
    ) {
        for image in self.tool_image_cache.get_mut().finish(key, result) {
            // Also frees the copy uploaded to each window's texture atlas.
            cx.drop_image(image, None);
        }
        cx.notify();
    }
}

/// Size of the tile for an image of `width` x `height` pixels.
fn tile_size(width: u32, height: u32) -> Size<Pixels> {
    let (width, height) = fit_within(width, height, MAX_TILE_WIDTH, MAX_TILE_HEIGHT);
    size(px(width.max(MIN_TILE_SIDE)), px(height.max(MIN_TILE_SIDE)))
}

/// Renders one tool image, starting its decode the first time it is shown.
pub(crate) fn render_tool_image(
    view: &Entity<ShaleRootView>,
    key: ToolImageKey,
    image: &ToolImage,
    p: ShalePalette,
    cx: &mut App,
) -> impl IntoElement + use<> {
    let state = view.read(cx).tool_image_cache.borrow_mut().lookup(key);
    let state = state.unwrap_or_else(|| {
        let image = image.clone();
        let decoded = cx.background_spawn(async move { decode(&image) });
        let view = view.downgrade();
        cx.spawn(async move |cx| {
            let result = decoded.await;
            // The view may have closed while the image was decoding.
            let _ = view.update(cx, |this, cx| this.finish_tool_image(key, result, cx));
        })
        .detach();
        ToolImageState::Loading
    });

    let description = format!(
        "{} image, {} by {} pixels",
        image.mime_type.trim_start_matches("image/").to_uppercase(),
        image.width,
        image.height
    );
    let (label, content) = match state {
        ToolImageState::Ready(data) => (
            description,
            img(ImageSource::Render(data))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
        ),
        ToolImageState::Loading => (format!("{description}, loading"), div().into_any_element()),
        ToolImageState::Failed(reason) => {
            let text = format!("Image not shown: {reason}");
            (
                text.clone(),
                div()
                    .px(px(10.))
                    .text_size(UiFontScale::from_app(cx).px(11.5))
                    .text_color(p.muted_foreground)
                    .child(text)
                    .into_any_element(),
            )
        }
    };
    let tile = tile_size(image.width, image.height);
    div()
        .id(SharedString::from(format!(
            "mcp-out-image-{}-{}",
            key.0, key.1
        )))
        .test_support()
        .role(AccessRole::Image)
        .aria_label(label)
        .w(tile.width)
        .h(tile.height)
        .max_w_full()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded(px(6.))
        .border_1()
        .border_color(p.border_subtle)
        .bg(p.muted)
        .child(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(pixels: u64) -> Result<DecodedImage, SharedString> {
        Ok(DecodedImage {
            image: Arc::new(RenderImage::new(Vec::new())),
            pixels,
        })
    }

    #[test]
    fn eviction_drops_the_oldest_hidden_image_and_never_a_visible_one() {
        let mut cache = ToolImageCache::default();
        let keys: Vec<ToolImageKey> = (0..3).map(|_| (ToolCallId::new(), 0)).collect();
        for key in &keys[..2] {
            cache.begin_render();
            assert!(cache.lookup(*key).is_none());
            assert!(
                cache
                    .finish(*key, decoded(MAX_CACHED_PIXELS / 2))
                    .is_empty()
            );
        }

        cache.begin_render();
        assert!(cache.lookup(keys[2]).is_none());
        assert_eq!(cache.finish(keys[2], decoded(1)).len(), 1);
        assert!(cache.entries.iter().all(|entry| entry.key != keys[0]));

        // Over budget, but everything is on screen.
        cache.begin_render();
        cache.lookup(keys[1]);
        cache.lookup(keys[2]);
        assert!(cache.finish(keys[2], decoded(MAX_CACHED_PIXELS)).is_empty());
        assert_eq!(cache.ready_count(), 2);
    }

    fn tool_image(width: u32, height: u32) -> ToolImage {
        let mut png = Cursor::new(Vec::new());
        image::GrayImage::new(width, height)
            .write_to(&mut png, ImageFormat::Png)
            .expect("encode png");
        ToolImage::from_base64(&shale_core::encode_base64(png.get_ref())).expect("png")
    }

    #[test]
    fn small_files_with_huge_dimensions_stay_in_budget_while_visible() {
        // 40 megapixels in a small file.
        let huge = tool_image(8_000, 5_000);
        assert!(huge.size_bytes < 1024 * 1024);
        let huge = decode(&huge).expect("decode");
        let size = huge.image.size(0);
        assert_eq!((size.width.0, size.height.0), (960, 600));

        let mut cache = ToolImageCache::default();
        cache.begin_render();
        for index in 0..MAX_TILES_PER_MESSAGE {
            let key = (ToolCallId::new(), index);
            assert!(cache.lookup(key).is_none());
            let result = DecodedImage {
                image: Arc::clone(&huge.image),
                pixels: huge.pixels,
            };
            assert!(cache.finish(key, Ok(result)).is_empty());
        }
        let visible: u64 = cache.entries.iter().map(|entry| entry.pixels).sum();
        assert!(visible <= MAX_CACHED_PIXELS, "{visible} pixels");

        // Graphics APIs refuse textures with a side above 16,384 pixels.
        let tall = decode(&tool_image(100, 20_000)).expect("decode");
        assert_eq!(tall.image.size(0).height.0, 640);
    }

    #[test]
    fn one_image_is_decoded_at_a_time() {
        let mut cache = ToolImageCache::default();
        let (first, second) = ((ToolCallId::new(), 0), (ToolCallId::new(), 0));
        assert!(cache.lookup(first).is_none());
        assert!(matches!(
            cache.lookup(second),
            Some(ToolImageState::Loading)
        ));
        cache.finish(first, decoded(1));
        assert!(cache.lookup(second).is_none());
    }

    #[test]
    fn shows_a_limited_number_of_images_per_message() {
        assert_eq!(shown_image_counts(&[1, 0, 3]), [1, 0, 3]);
        assert_eq!(shown_image_counts(&[500]), [MAX_TOOL_IMAGES_PER_CALL]);
        assert_eq!(shown_image_counts(&[8, 8, 8, 8, 6]), [2, 8, 8, 8, 6]);
    }

    #[test]
    fn tiles_keep_aspect_ratio_within_limits() {
        assert_eq!(tile_size(100, 50), size(px(100.), px(50.)));
        assert_eq!(tile_size(960, 320), size(px(480.), px(160.)));
        assert_eq!(tile_size(640, 640), size(px(320.), px(320.)));
        assert_eq!(tile_size(1, 1), size(px(24.), px(24.)));
        assert_eq!(tile_size(1000, 30_000), size(px(24.), px(320.)));
    }
}
