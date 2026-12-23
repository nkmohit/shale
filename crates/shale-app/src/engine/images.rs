//! Checks that image attachments are readable and fits them to provider limits by
//! re-encoding or downscaling them.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Cursor;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader};
use shale_core::{Attachment, AttachmentKind, Message, sniff_image_mime};
use shale_providers::ImageLimits;
use tokio_util::sync::CancellationToken;

/// Largest decoded pixel buffer accepted, so a small file cannot expand without bound.
const MAX_DECODED_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// JPEG qualities tried at each size before the image is scaled down further.
const JPEG_QUALITIES: [u8; 2] = [90, 80];

/// Scale applied between attempts while the encoded image is still too large.
const SHRINK_STEP: f64 = 0.75;

/// Bounds of [`FitCache`]. Most entries are a verdict without image data.
const MAX_CACHED_FITS: usize = 512;
const MAX_CACHED_FIT_BYTES: usize = 32 * 1024 * 1024;

const DAMAGED: &str = "it is damaged or incomplete";
const STOPPED: &str = "the turn was stopped";

/// A re-encoded image and its MIME type.
#[derive(Debug)]
struct ReencodedImage {
    bytes: Vec<u8>,
    mime_type: &'static str,
}

/// What to send for an image that a provider can read.
#[derive(Debug, Clone)]
enum FittedImage {
    Unchanged {
        size_bytes: u64,
        mime_type: &'static str,
    },
    Replaced {
        size_bytes: u64,
        mime_type: &'static str,
        data_base64: Arc<str>,
    },
}

/// The outcome for one image, or the reason why it cannot be sent.
type FitResult = Result<FittedImage, String>;

/// Identifies image data and the limits it was fitted to. It uses the content and not
/// the attachment id, so that the answer stays right if data changes under one id.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FitKey {
    data_hash: u64,
    data_len: usize,
    limits: ImageLimits,
}

/// Remembers recent outcomes, because every turn replays all images of a conversation
/// and decoding them each time is slow. The oldest entries are dropped first.
struct FitCache {
    entries: VecDeque<(FitKey, FitResult)>,
    bytes: usize,
}

static FIT_CACHE: Mutex<FitCache> = Mutex::new(FitCache {
    entries: VecDeque::new(),
    bytes: 0,
});

impl FitCache {
    fn get(&self, key: FitKey) -> Option<FitResult> {
        self.entries
            .iter()
            .find(|(entry_key, _)| *entry_key == key)
            .map(|(_, result)| result.clone())
    }

    fn insert(&mut self, key: FitKey, result: FitResult) {
        // Two turns can fit the same image at the same time.
        if self.get(key).is_some() {
            return;
        }
        self.bytes += cached_bytes(&result);
        self.entries.push_back((key, result));
        while self.entries.len() > MAX_CACHED_FITS || self.bytes > MAX_CACHED_FIT_BYTES {
            let Some((_, dropped)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= cached_bytes(&dropped);
        }
    }
}

fn cached_bytes(result: &FitResult) -> usize {
    match result {
        Ok(FittedImage::Replaced { data_base64, .. }) => data_base64.len(),
        Ok(FittedImage::Unchanged { .. }) | Err(_) => 0,
    }
}

/// Whether a JPEG has an end marker after its first scan starts.
///
/// The decoder fills the missing part of a cut-off JPEG with gray instead of failing.
/// Segments before the scan are skipped, because an embedded thumbnail has an end
/// marker of its own.
fn jpeg_has_end_marker(bytes: &[u8]) -> bool {
    let mut position = 2;
    while let Some([0xFF, marker, rest @ ..]) = bytes.get(position..) {
        match (*marker, rest) {
            // Start of scan.
            (0xDA, _) => break,
            // Fill byte before a marker.
            (0xFF, _) => position += 1,
            // Markers without a length.
            (0x01 | 0xD0..=0xD7, _) => position += 2,
            (_, [high, low, ..]) => {
                position += 2 + usize::from(u16::from_be_bytes([*high, *low]));
            }
            _ => return false,
        }
    }
    bytes
        .get(position..)
        .is_some_and(|scan| scan.windows(2).any(|pair| pair == [0xFF, 0xD9]))
}

/// Whether the file ends the way its format requires. Only meaningful for an image
/// whose first frame decodes.
fn has_proper_end(bytes: &[u8], format: ImageFormat) -> bool {
    match format {
        ImageFormat::Png => bytes.windows(4).rev().any(|chunk| chunk == b"IEND"),
        ImageFormat::Gif => bytes.last() == Some(&0x3B),
        _ => true,
    }
}

/// Returns `None` when `bytes` are a readable image that already fits `limits`, or a
/// converted version otherwise.
///
/// Opaque images over a size limit become JPEG, which usually fits at full resolution.
/// Other conversions, and images with transparency, use PNG. Only the first frame of an
/// animation survives.
///
/// Content that is damaged or not a supported image format is an error at any size,
/// because providers reject it.
fn fit_to_limits(
    bytes: &[u8],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<Option<ReencodedImage>, String> {
    let mime_type =
        sniff_image_mime(bytes).ok_or("its content is not a PNG, JPEG, WebP, or GIF image")?;
    let format = ImageFormat::from_mime_type(mime_type).ok_or(DAMAGED)?;
    let damaged = |err: image::ImageError| {
        tracing::debug!(error = %err, "image attachment cannot be decoded");
        DAMAGED.to_owned()
    };
    let stop_requested = || {
        if cancel.is_cancelled() {
            Err(STOPPED.to_owned())
        } else {
            Ok(())
        }
    };

    stop_requested()?;
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .map_err(damaged)?;
    if decoder.total_bytes() > MAX_DECODED_IMAGE_BYTES {
        return Err("it has too many pixels".into());
    }
    if format == ImageFormat::Jpeg && !jpeg_has_end_marker(bytes) {
        return Err(DAMAGED.into());
    }
    let (width, height) = decoder.dimensions();
    // Re-encoding drops EXIF metadata, so bake the camera rotation into the pixels.
    let orientation = decoder.orientation().map_err(damaged)?;
    #[cfg(test)]
    tests::DECODE_COUNT.with(|count| count.set(count.get() + 1));
    let mut image = DynamicImage::from_decoder(decoder).map_err(damaged)?;

    let is_within_size = bytes.len() <= limits.max_bytes
        && limits
            .max_dimension
            .is_none_or(|max| width.max(height) <= max);
    if is_within_size && limits.mime_types.contains(&mime_type) && has_proper_end(bytes, format) {
        return Ok(None);
    }

    image.apply_orientation(orientation);
    let has_transparency =
        image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel.0[3] != u8::MAX);
    let image = if has_transparency {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    };

    let not_converted = |err: image::ImageError| format!("it could not be converted: {err}");
    let longest_side = image.width().max(image.height());
    let mut target_side = longest_side.min(limits.max_dimension.unwrap_or(u32::MAX));
    // Without a size problem, a lossless copy is likely to fit.
    let mut try_png = has_transparency || is_within_size;
    while target_side > 0 {
        stop_requested()?;
        let resized;
        let candidate = if target_side < longest_side {
            resized = image.resize(target_side, target_side, FilterType::Triangle);
            &resized
        } else {
            &image
        };
        if try_png {
            let mut png = Vec::new();
            candidate
                .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                .map_err(not_converted)?;
            if png.len() <= limits.max_bytes {
                return Ok(Some(ReencodedImage {
                    bytes: png,
                    mime_type: "image/png",
                }));
            }
        }
        if !has_transparency {
            try_png = false;
            for quality in JPEG_QUALITIES {
                stop_requested()?;
                let mut jpeg = Vec::new();
                candidate
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, quality))
                    .map_err(not_converted)?;
                if jpeg.len() <= limits.max_bytes {
                    return Ok(Some(ReencodedImage {
                        bytes: jpeg,
                        mime_type: "image/jpeg",
                    }));
                }
            }
        }
        target_side = (f64::from(target_side) * SHRINK_STEP) as u32;
    }
    Err("it could not be made small enough".into())
}

/// Decodes and fits base64 image data, or returns the remembered outcome.
fn fit_image_data(data: &str, limits: ImageLimits, cancel: &CancellationToken) -> FitResult {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    let key = FitKey {
        data_hash: hasher.finish(),
        data_len: data.len(),
        limits,
    };
    let cache = || FIT_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(result) = cache().get(key) {
        return result;
    }

    let result = STANDARD
        .decode(data)
        .map_err(|_| DAMAGED.to_owned())
        .and_then(|bytes| {
            Ok(match fit_to_limits(&bytes, limits, cancel)? {
                Some(converted) => FittedImage::Replaced {
                    size_bytes: converted.bytes.len() as u64,
                    mime_type: converted.mime_type,
                    data_base64: shale_core::encode_base64(&converted.bytes).into(),
                },
                None => FittedImage::Unchanged {
                    size_bytes: bytes.len() as u64,
                    mime_type: sniff_image_mime(&bytes).ok_or(DAMAGED)?,
                },
            })
        });
    // A stopped attempt says nothing about the image.
    if !cancel.is_cancelled() {
        cache().insert(key, result.clone());
    }
    result
}

/// Checks that an image attachment is readable, fits it to `limits`, and corrects its
/// MIME type and size to match the actual bytes. Other attachments are left alone.
///
/// # Errors
/// Returns the reason when the image has no data, is damaged, has an unsupported format,
/// or cannot be made to fit, or when `cancel` was triggered. The attachment is unchanged
/// then.
pub(super) fn fit_image_attachment(
    attachment: &mut Attachment,
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if attachment.kind != AttachmentKind::Image {
        return Ok(());
    }
    let data = attachment.data_base64.as_deref().unwrap_or_default().trim();
    if data.is_empty() {
        // Imports from other apps often carry only the name of an image.
        return Err("the conversation does not contain its data".into());
    }
    match fit_image_data(data, limits, cancel)? {
        FittedImage::Unchanged {
            size_bytes,
            mime_type,
        } => {
            attachment.size_bytes = size_bytes;
            attachment.mime_type = mime_type.to_owned();
        }
        FittedImage::Replaced {
            size_bytes,
            mime_type,
            data_base64,
        } => {
            attachment.size_bytes = size_bytes;
            attachment.mime_type = mime_type.to_owned();
            attachment.data_base64 = Some(data_base64.as_ref().to_owned());
        }
    }
    Ok(())
}

/// Fits attachments of a new message before it is stored, so that later turns do not
/// have to shrink them again. An image that cannot be fitted is kept as it is, and
/// [`fit_history_images`] reports it when the request is built.
pub(super) fn fit_new_attachments(attachments: &mut [Attachment]) {
    let never_cancelled = CancellationToken::new();
    for attachment in attachments {
        if let Err(reason) = fit_image_attachment(
            attachment,
            shale_providers::PORTABLE_IMAGE_LIMITS,
            &never_cancelled,
        ) {
            tracing::warn!(attachment_id = %attachment.id, reason, "could not fit new image");
        }
    }
}

/// Fits every image replayed in `history` to the limits of the active provider.
///
/// An image that cannot be fitted is replaced by a note in its message. Sending it
/// would fail this turn and every later turn of the conversation. Returns one
/// description per omitted image.
///
/// Returns early when `cancel` is triggered. The history is then only partly fitted and
/// must not be sent.
pub(super) fn fit_history_images(
    history: &mut [Message],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Vec<String> {
    let mut omitted = Vec::new();
    for message in history {
        let mut notes = Vec::new();
        message.attachments.retain_mut(|attachment| {
            match fit_image_attachment(attachment, limits, cancel) {
                Ok(()) => true,
                Err(_) if cancel.is_cancelled() => true,
                Err(reason) => {
                    notes.push(format!("`{}` was not sent: {reason}", attachment.name));
                    false
                }
            }
        });
        for note in &notes {
            if !message.content.is_empty() {
                message.content.push_str("\n\n");
            }
            message.content.push_str(&format!("[Image {note}]"));
        }
        omitted.append(&mut notes);
    }
    omitted
}

/// Text of the warning for the images that [`fit_history_images`] left out. Imported
/// conversations can hold many, so only the latest are named.
pub(super) fn omitted_images_warning(omitted: &[String]) -> String {
    const MAX_NAMED: usize = 5;
    let hidden = omitted.len().saturating_sub(MAX_NAMED);
    let named = omitted[hidden..].join("\n");
    if hidden == 0 {
        named
    } else {
        format!("{named}\nEarlier images that were not sent: {hidden}")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use image::{Rgba, RgbaImage};
    use shale_core::{AttachmentId, ConversationId};

    use super::*;

    thread_local! {
        /// Counts full decodes on this thread, to show that the cache avoids them.
        pub(super) static DECODE_COUNT: Cell<u32> = const { Cell::new(0) };
    }

    const LIMITS: ImageLimits = ImageLimits {
        max_bytes: 40_000,
        max_dimension: Some(400),
        mime_types: shale_providers::ALLOWED_IMAGE_MIMES,
    };

    fn fit(attachment: &mut Attachment, limits: ImageLimits) -> Result<(), String> {
        fit_image_attachment(attachment, limits, &CancellationToken::new())
    }

    fn fit_history(history: &mut [Message], limits: ImageLimits) -> Vec<String> {
        fit_history_images(history, limits, &CancellationToken::new())
    }

    fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image
            .write_to(&mut Cursor::new(&mut bytes), format)
            .expect("encode image");
        bytes
    }

    /// A small picture with enough detail to have real image data.
    fn gradient() -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, ((x * y) % 251) as u8])
        }))
    }

    /// Noise barely compresses, so small test images still exceed a byte limit.
    fn noise_png(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        let mut seed = 0x2545_F491_u32;
        let pixels = RgbaImage::from_fn(width, height, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let [r, g, b, _] = seed.to_le_bytes();
            Rgba([r, g, b, alpha])
        });
        let mut png = Vec::new();
        pixels
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode png");
        png
    }

    fn attachment(name: &str, mime_type: &str, bytes: &[u8]) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            name: name.into(),
            mime_type: mime_type.into(),
            kind: AttachmentKind::Image,
            size_bytes: bytes.len() as u64,
            path: None,
            data_base64: Some(shale_core::encode_base64(bytes)),
        }
    }

    fn decoded(attachment: &Attachment) -> Vec<u8> {
        STANDARD
            .decode(attachment.data_base64.as_deref().expect("data"))
            .expect("valid base64")
    }

    #[test]
    fn oversized_images_shrink_and_keep_transparency() {
        for (alpha, expected_mime) in [(255, "image/jpeg"), (128, "image/png")] {
            let png = noise_png(300, 200, alpha);
            assert!(png.len() > LIMITS.max_bytes);
            let mut att = attachment("shot.png", "image/png", &png);
            fit(&mut att, LIMITS).expect("fits");

            let bytes = decoded(&att);
            assert!(bytes.len() <= LIMITS.max_bytes);
            assert_eq!(att.size_bytes, bytes.len() as u64);
            assert_eq!(att.mime_type, expected_mime);
            assert_eq!(sniff_image_mime(&bytes), Some(expected_mime));
            let image = image::load_from_memory(&bytes).expect("decodable");
            assert_eq!(image.color().has_alpha(), alpha != 255);
        }
    }

    #[test]
    fn dimension_limit_applies_to_small_files() {
        let mut tall = Vec::new();
        RgbaImage::from_pixel(10, 800, Rgba([1, 2, 3, 255]))
            .write_to(&mut Cursor::new(&mut tall), ImageFormat::Png)
            .expect("encode png");
        assert!(tall.len() < LIMITS.max_bytes);
        let mut att = attachment("tall.png", "image/png", &tall);
        fit(&mut att, LIMITS).expect("fits");
        let image = image::load_from_memory(&decoded(&att)).expect("decodable");
        assert_eq!((image.width(), image.height()), (5, 400));
    }

    #[test]
    fn camera_rotation_survives_reencoding() {
        let mut jpeg = Vec::new();
        DynamicImage::new_rgb8(500, 100)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .expect("encode jpeg");
        // EXIF APP1 segment with a single Orientation tag of 6 (rotate 90 degrees).
        let mut exif = vec![0xFF, 0xE1, 0x00, 0x22];
        exif.extend_from_slice(b"Exif\0\0MM\0\x2A\0\0\0\x08");
        exif.extend_from_slice(&[0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, 0, 0, 0, 0]);
        jpeg.splice(2..2, exif);

        let fitted = fit_to_limits(&jpeg, LIMITS, &CancellationToken::new())
            .expect("resizable")
            .expect("over the dimension limit");
        let image = image::load_from_memory(&fitted.bytes).expect("decodable");
        assert_eq!((image.width(), image.height()), (80, 400));
    }

    #[test]
    fn images_within_limits_keep_their_bytes_but_get_the_real_mime_type() {
        let png = noise_png(20, 20, 255);
        let mut att = attachment("photo.jpg", "image/jpeg", &png);
        fit(&mut att, LIMITS).expect("fits");
        assert_eq!(decoded(&att), png);
        assert_eq!(att.mime_type, "image/png");
    }

    /// Older builds stored any bytes that had an image extension.
    #[test]
    fn history_drops_small_images_of_an_unrecognized_format() {
        let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
        assert!(heic.len() < LIMITS.max_bytes);
        let mut message = Message::user(ConversationId::new(), None, "look");
        message.attachments = vec![
            attachment("photo.jpg", "image/jpeg", heic),
            attachment("small.png", "image/png", &noise_png(20, 20, 255)),
        ];
        let mut history = [message];

        let omitted = fit_history(&mut history, LIMITS);

        assert_eq!(omitted.len(), 1);
        assert_eq!(history[0].attachments.len(), 1);
        assert_eq!(history[0].attachments[0].name, "small.png");
        assert_eq!(
            history[0].content,
            "look\n\n[Image `photo.jpg` was not sent: \
             its content is not a PNG, JPEG, WebP, or GIF image]"
        );
    }

    #[test]
    fn history_drops_only_images_that_cannot_be_fitted() {
        let mut message = Message::user(ConversationId::new(), None, "look");
        let mut corrupt = b"\x89PNG\r\n\x1a\n".to_vec();
        corrupt.resize(LIMITS.max_bytes + 1, 0);
        message.attachments = vec![
            attachment("corrupt.png", "image/png", &corrupt),
            attachment("big.png", "image/png", &noise_png(300, 200, 255)),
        ];
        let mut history = [message];

        let omitted = fit_history(&mut history, LIMITS);

        assert_eq!(omitted.len(), 1);
        assert!(omitted[0].contains("corrupt.png"), "{omitted:?}");
        assert_eq!(history[0].attachments.len(), 1);
        assert_eq!(history[0].attachments[0].name, "big.png");
        assert!(history[0].attachments[0].size_bytes <= LIMITS.max_bytes as u64);
        assert!(
            history[0]
                .content
                .starts_with("look\n\n[Image `corrupt.png` was not sent:"),
            "{}",
            history[0].content
        );
    }

    /// Providers answer a damaged image with an error on every turn that replays it.
    #[test]
    fn history_drops_damaged_images_under_the_size_limit() {
        let whole_jpeg = encoded(&gradient(), ImageFormat::Jpeg);
        // A camera file keeps a complete thumbnail in front of the cut-off picture.
        let mut jpeg_with_thumbnail = whole_jpeg.clone();
        let mut thumbnail = vec![0xFF, 0xE1];
        thumbnail.extend_from_slice(&(whole_jpeg.len() as u16 + 2).to_be_bytes());
        thumbnail.extend_from_slice(&whole_jpeg);
        jpeg_with_thumbnail.splice(2..2, thumbnail);

        let mut message = Message::user(ConversationId::new(), None, "look");
        for (name, bytes) in [
            ("cut.png", encoded(&gradient(), ImageFormat::Png)),
            ("cut.jpg", whole_jpeg),
            ("cut-camera.jpg", jpeg_with_thumbnail),
            ("cut.webp", encoded(&gradient(), ImageFormat::WebP)),
            ("cut.gif", encoded(&gradient(), ImageFormat::Gif)),
        ] {
            assert!(bytes.len() < LIMITS.max_bytes);
            let mut whole = attachment(name, "image/png", &bytes);
            fit(&mut whole, LIMITS).expect("the whole file is readable");
            assert_eq!(decoded(&whole), bytes, "{name}");
            message
                .attachments
                .push(attachment(name, "image/png", &bytes[..bytes.len() * 3 / 4]));
        }
        message
            .attachments
            .push(attachment("header.png", "image/png", b"\x89PNG\r\n\x1a\n"));
        let mut not_base64 = attachment("edited.png", "image/png", b"");
        not_base64.data_base64 = Some("iVBORw0KGgo*".into());
        message.attachments.push(not_base64);
        // ChatGPT and Claude imports know the name of an image, but not its data.
        let mut imported = attachment("imported.png", "image/png", b"");
        imported.data_base64 = None;
        message.attachments.push(imported);
        let count = message.attachments.len();
        let mut history = [message];

        let omitted = fit_history(&mut history, LIMITS);

        assert_eq!(history[0].attachments, [], "{omitted:?}");
        assert_eq!(omitted.len(), count);
        for note in &omitted {
            assert!(history[0].content.contains(note), "{note}");
        }
        assert!(omitted[count - 1].contains("does not contain its data"));
    }

    #[test]
    fn gif_becomes_png_for_providers_that_do_not_read_it() {
        use shale_core::ProviderKind;

        let red = RgbaImage::from_pixel(8, 8, Rgba([255, 0, 0, 255]));
        let blue = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 255, 255]));
        let mut gif = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut gif)
            .encode_frames([red, blue].map(image::Frame::new))
            .expect("encode gif");

        for (kind, expected_mime) in [
            (ProviderKind::Anthropic, "image/gif"),
            (ProviderKind::Google, "image/png"),
            (ProviderKind::OpenAi, "image/png"),
            (ProviderKind::OpenRouter, "image/png"),
            (ProviderKind::LmStudio, "image/png"),
        ] {
            let mut att = attachment("loop.gif", "image/gif", &gif);
            fit(&mut att, shale_providers::image_limits(kind)).expect("fits");
            assert_eq!(att.mime_type, expected_mime, "{kind:?}");
            let bytes = decoded(&att);
            assert_eq!(sniff_image_mime(&bytes), Some(expected_mime));
            let first_frame = image::load_from_memory(&bytes).expect("decodable");
            assert_eq!(
                first_frame.to_rgba8().get_pixel(0, 0),
                &Rgba([255, 0, 0, 255])
            );
        }
    }

    #[test]
    fn replayed_images_are_decoded_once() {
        let mut message = Message::user(ConversationId::new(), None, "look");
        let whole = noise_png(31, 17, 255);
        message.attachments = vec![
            attachment("fine.png", "image/png", &whole),
            attachment("cut.png", "image/png", &whole[..whole.len() / 2]),
            attachment("big.png", "image/png", &noise_png(301, 201, 255)),
        ];
        let mut first = [message.clone()];
        let mut second = [message];

        let first_omitted = fit_history(&mut first, LIMITS);
        let decodes = DECODE_COUNT.with(Cell::get);
        assert_eq!(decodes, 3);
        let second_omitted = fit_history(&mut second, LIMITS);

        assert_eq!(DECODE_COUNT.with(Cell::get), decodes);
        assert_eq!(first_omitted.len(), 1);
        assert_eq!(first_omitted, second_omitted);
        assert_eq!(first[0].attachments, second[0].attachments);
        assert_eq!(first[0].content, second[0].content);
    }

    #[test]
    fn stopping_skips_the_work_and_is_not_remembered_as_a_failure() {
        let mut message = Message::user(ConversationId::new(), None, "look");
        message.attachments = vec![attachment(
            "big.png",
            "image/png",
            &noise_png(302, 202, 255),
        )];
        let mut history = [message];
        let cancel = CancellationToken::new();
        cancel.cancel();

        assert!(fit_history_images(&mut history, LIMITS, &cancel).is_empty());
        assert_eq!(DECODE_COUNT.with(Cell::get), 0);

        assert!(fit_history(&mut history, LIMITS).is_empty());
        assert!(history[0].attachments[0].size_bytes <= LIMITS.max_bytes as u64);
    }

    #[test]
    fn cache_stays_within_its_bounds() {
        let mut cache = FitCache {
            entries: VecDeque::new(),
            bytes: 0,
        };
        let key = |data_hash| FitKey {
            data_hash,
            data_len: 1,
            limits: LIMITS,
        };
        for hash in 0..=MAX_CACHED_FITS as u64 {
            cache.insert(key(hash), Err(DAMAGED.into()));
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_FITS);
        assert!(cache.get(key(0)).is_none());

        let large: Arc<str> = "A".repeat(MAX_CACHED_FIT_BYTES / 2 + 1).into();
        for hash in [1_000, 1_001] {
            cache.insert(
                key(hash),
                Ok(FittedImage::Replaced {
                    size_bytes: 1,
                    mime_type: "image/png",
                    data_base64: Arc::clone(&large),
                }),
            );
        }
        assert!(cache.bytes <= MAX_CACHED_FIT_BYTES);
        assert!(cache.get(key(1_000)).is_none());
        assert!(cache.get(key(1_001)).is_some());
    }

    #[test]
    fn warning_names_only_the_latest_images() {
        let omitted: Vec<String> = (1..=7).map(|index| format!("image {index}")).collect();
        assert_eq!(omitted_images_warning(&omitted[..2]), "image 1\nimage 2");
        assert_eq!(
            omitted_images_warning(&omitted),
            "image 3\nimage 4\nimage 5\nimage 6\nimage 7\n\
             Earlier images that were not sent: 2"
        );
    }
}
