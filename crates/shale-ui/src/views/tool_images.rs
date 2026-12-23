//! Inline display of images returned by MCP tools.
//!
//! Image bytes come from untrusted servers or from a stored conversation, so
//! they are checked again before decoding, and decoding always runs on the
//! background executor. Tiles have a fixed size computed from the recorded
//! dimensions, which keeps virtualized row heights stable while images load.

use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, Image, ImageFormat, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Pixels, RenderImage,
    SharedString, Size, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    SvgRenderer, TestSupportExt as _, div, img, px, size,
};
use shale_core::{MAX_IMAGE_PIXELS, ToolCallId, ToolImage};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

/// Decoded pixels kept for images that are no longer on screen (128 MB of RGBA).
const MAX_CACHED_PIXELS: u64 = 32_000_000;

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
}

impl ToolImageCache {
    /// Marks the start of a root render, so eviction can tell which images are
    /// still on screen. Evicting a visible one would decode it again forever.
    pub(crate) fn begin_render(&mut self) {
        self.render_pass = self.render_pass.wrapping_add(1);
    }

    /// Returns the image state, or `None` after recording it as loading, in
    /// which case the caller starts the decode.
    fn lookup(&mut self, key: ToolImageKey) -> Option<ToolImageState> {
        let last_seen = self.render_pass;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.last_seen = last_seen;
            return Some(entry.state.clone());
        }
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

/// Checks and decodes an image. Runs on the background executor.
fn decode(image: &ToolImage, svg_renderer: SvgRenderer) -> Result<DecodedImage, SharedString> {
    let (bytes, info) = image.verify().map_err(|err| err.to_string())?;
    // Every frame of an animation is decoded into memory at once.
    let pixels = info.decoded_pixels();
    if pixels > MAX_IMAGE_PIXELS {
        return Err("the animation is too large to preview".into());
    }
    let format = match info.mime_type {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/webp" => ImageFormat::Webp,
        "image/gif" => ImageFormat::Gif,
        _ => return Err("unsupported format".into()),
    };
    let image = Image::from_bytes(format, bytes)
        .to_image_data(svg_renderer)
        .map_err(|_| SharedString::from("the image data is damaged"))?;
    Ok(DecodedImage { image, pixels })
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

/// Scales `width` x `height` down to the tile limits.
fn tile_size(width: u32, height: u32) -> Size<Pixels> {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (MAX_TILE_WIDTH / width)
        .min(MAX_TILE_HEIGHT / height)
        .min(1.);
    size(
        px((width * scale).max(MIN_TILE_SIDE)),
        px((height * scale).max(MIN_TILE_SIDE)),
    )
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
        let svg_renderer = cx.svg_renderer();
        let decoded = cx.background_spawn(async move { decode(&image, svg_renderer) });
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
            // No element id: GPUI then shows only the first frame of an
            // animation, which is also the one frame that models see.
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
                    .text_size(px(11.5))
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

    #[test]
    fn tiles_keep_aspect_ratio_within_limits() {
        assert_eq!(tile_size(100, 50), size(px(100.), px(50.)));
        assert_eq!(tile_size(960, 320), size(px(480.), px(160.)));
        assert_eq!(tile_size(640, 640), size(px(320.), px(320.)));
        assert_eq!(tile_size(1, 1), size(px(24.), px(24.)));
        assert_eq!(tile_size(1000, 30_000), size(px(24.), px(320.)));
    }
}
