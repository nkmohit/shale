//! Checks that image attachments are readable and fits them to provider limits by
//! re-encoding or downscaling them.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, GenericImageView as _, ImageDecoder as _, ImageError, ImageFormat, ImageReader,
    ImageResult,
};
use sha2::{Digest as _, Sha256};
use shale_core::{
    Attachment, AttachmentKind, Message, ToolCallOutput, ToolImage, ToolOutputPart,
    hidden_images_note, sniff_image_mime,
};
use shale_providers::{ImageLimits, MAX_TOOL_IMAGES_PER_REQUEST};
use tokio_util::sync::CancellationToken;

use super::image_metadata::strip_image_metadata;

const MIB: u64 = 1024 * 1024;

/// Largest image that is decoded. A small file can announce any size, so this is checked
/// against the header. Phone photos of 108 megapixels fit.
const MAX_IMAGE_PIXELS: u64 = 120_000_000;

/// Largest decoded pixel buffer.
const MAX_DECODED_IMAGE_BYTES: u64 = 512 * MIB;

/// Most memory that the pixel buffers of one image may need at the same time, including
/// the ones that decoding, converting, resizing and encoding use in between. The file
/// itself is not counted; it is at most [`shale_core::MAX_IMAGE_BYTES`].
const MAX_WORKING_BYTES: u64 = 1280 * MIB;

/// Most memory the PNG decoder may reserve for one row and for metadata.
const MAX_PNG_ROW_BYTES: u64 = 32 * MIB;

/// Most memory the GIF decoder may use for a frame that does not cover the image.
const MAX_GIF_FRAME_BYTES: u64 = 512 * MIB;

/// Longest side of a re-encoded image. JPEG cannot store more.
const MAX_ENCODED_SIDE: u32 = 65_535;

/// JPEG qualities tried at each size before the image is scaled down further.
const JPEG_QUALITIES: [u8; 2] = [90, 80];

/// Scale applied between attempts while the encoded image is still too large.
const SHRINK_STEP: f64 = 0.75;

/// Bounds of [`FitCache`]. Most entries are a verdict without image data.
const MAX_CACHED_FITS: usize = 4096;
const MAX_CACHED_FIT_BYTES: usize = 64 * 1024 * 1024;

/// How long a cached entry is safe from being replaced after its last use.
const CACHE_ENTRY_IN_USE: Duration = Duration::from_secs(5 * 60);

const UNREADABLE: &str =
    "Shale could not read it (damaged or incomplete, or an unsupported variant of its format)";
const TOO_MANY_PIXELS: &str = "it has too many pixels";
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
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FitKey {
    data_sha256: [u8; 32],
    limits: ImageLimits,
}

/// Remembers recent outcomes, because every turn replays all images of a conversation
/// and decoding them each time is slow.
///
/// Images are looked up in the same order on every turn. If a full cache dropped its
/// oldest entry for each new one, a conversation just above the bounds would lose every
/// entry right before its next use. So entries in recent use stay, and what does not fit
/// next to them is not cached.
struct FitCache {
    entries: HashMap<FitKey, CachedFit>,
    bytes: usize,
}

struct CachedFit {
    result: FitResult,
    last_used: Instant,
}

static FIT_CACHE: LazyLock<Mutex<FitCache>> = LazyLock::new(|| Mutex::new(FitCache::new()));

impl FitCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, key: &FitKey, now: Instant) -> Option<FitResult> {
        let entry = self.entries.get_mut(key)?;
        entry.last_used = now;
        Some(entry.result.clone())
    }

    fn insert(&mut self, key: FitKey, result: FitResult, now: Instant) {
        let new_bytes = cached_bytes(&result);
        // Two turns can fit the same image at the same time.
        if self.entries.contains_key(&key) || new_bytes > MAX_CACHED_FIT_BYTES {
            return;
        }
        loop {
            let lacks_bytes = self.bytes + new_bytes > MAX_CACHED_FIT_BYTES;
            if !lacks_bytes && self.entries.len() < MAX_CACHED_FITS {
                break;
            }
            // Dropping a verdict without image data would not free any bytes.
            let oldest = self
                .entries
                .iter()
                .filter(|(_, entry)| !lacks_bytes || cached_bytes(&entry.result) > 0)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, entry)| (*key, entry.last_used));
            let Some((oldest_key, last_used)) = oldest else {
                return;
            };
            if now.saturating_duration_since(last_used) < CACHE_ENTRY_IN_USE {
                return;
            }
            if let Some(dropped) = self.entries.remove(&oldest_key) {
                self.bytes -= cached_bytes(&dropped.result);
            }
        }
        self.bytes += new_bytes;
        self.entries.insert(
            key,
            CachedFit {
                result,
                last_used: now,
            },
        );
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
pub(super) fn jpeg_has_end_marker(bytes: &[u8]) -> bool {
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
        ImageFormat::Jpeg => jpeg_has_end_marker(bytes),
        _ => true,
    }
}

/// Returns the bytes to decode: `bytes`, without metadata that the decoders handle badly.
fn decoder_input(bytes: &[u8], format: ImageFormat) -> Cow<'_, [u8]> {
    /// Starts each "extended XMP" segment of a JPEG.
    const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
    /// Flags in the header of an extended WebP, and the chunks that they announce.
    const WEBP_METADATA: [(u8, &[u8]); 2] = [(0x08, b"EXIF"), (0x04, b"XMP ")];

    let mut input = Cow::Borrowed(bytes);
    match format {
        // The decoder goes through all extended XMP segments again after every later
        // segment, so a crafted file could keep it busy for very long. The metadata is not
        // needed: with another name, the decoder skips it.
        ImageFormat::Jpeg => {
            let mut position = 0;
            while let Some(found) = bytes[position..]
                .windows(EXTENDED_XMP.len())
                .position(|window| window == EXTENDED_XMP)
            {
                input.to_mut()[position + found] = b'-';
                position += found + EXTENDED_XMP.len();
            }
        }
        // The decoder refuses a file that lacks announced metadata. Other readers do not.
        ImageFormat::WebP if bytes.get(12..16) == Some(b"VP8X") && bytes.len() > 20 => {
            for (flag, chunk) in WEBP_METADATA {
                if bytes[20] & flag != 0 && !bytes.windows(4).any(|window| window == chunk) {
                    input.to_mut()[20] &= !flag;
                }
            }
        }
        _ => {}
    }
    input
}

/// Decodes a JPEG that lacks its end marker with extra data at its end, and returns a
/// digest of the pixels.
///
/// The decoder fills missing picture data instead of failing. The extra data changes the
/// picture only if some of it was missing, so an equal digest without the extra data
/// means that the picture is complete. A digest avoids two decoded copies in memory.
fn digest_with_extra_jpeg_data(bytes: &[u8]) -> Option<[u8; 32]> {
    let mut end = bytes.len();
    // Half of a cut-off end marker.
    while end > 0 && bytes[end - 1] == 0xFF {
        end -= 1;
    }
    let extended = [&bytes[..end], &[0x55; 1024], &[0xFF, 0xD9]].concat();
    let image = image::load_from_memory_with_format(&extended, ImageFormat::Jpeg).ok()?;
    Some(Sha256::digest(image.as_bytes()).into())
}

/// Upper bound for the memory that the pixel buffers of an image need at one time while
/// it is decoded and converted. Resizing and encoding check [`MAX_WORKING_BYTES`] on
/// their own, because they have alternatives that need less.
fn required_memory(format: ImageFormat, width: u32, height: u32, decoded_bytes: u64) -> u64 {
    let pixels = u64::from(width) * u64::from(height);
    let decoder_buffers = match format {
        // Up to six rows, in a buffer that doubles when it grows, and metadata.
        ImageFormat::Png => 16 * MAX_PNG_ROW_BYTES,
        ImageFormat::Gif => MAX_GIF_FRAME_BYTES,
        // A progressive JPEG keeps 2 bytes for each pixel of up to 4 components, and
        // rounds both sides up to whole blocks.
        ImageFormat::Jpeg => (u64::from(width) + 64) * (u64::from(height) + 64) * 8,
        // Planes, the frame and the canvas of an animated WebP.
        _ => pixels * 10,
    };
    let decode = decoded_bytes + decoder_buffers;
    let rotate = decoded_bytes * 2;
    let convert = decoded_bytes + pixels * 4;
    decode.max(rotate).max(convert)
}

/// Checks the size of an image, as read from its header, before it is decoded.
pub(super) fn check_decoded_size(
    format: ImageFormat,
    width: u32,
    height: u32,
    decoded_bytes: u64,
) -> Result<(), String> {
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
        || decoded_bytes > MAX_DECODED_IMAGE_BYTES
        || required_memory(format, width, height, decoded_bytes) > MAX_WORKING_BYTES
    {
        return Err(TOO_MANY_PIXELS.into());
    }
    Ok(())
}

/// Scales `width` x `height` down so that the longest side becomes `side`.
fn scaled_dimensions(width: u32, height: u32, side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if side >= longest {
        return (width, height);
    }
    let scale = f64::from(side) / f64::from(longest);
    let scaled = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// The longest side at which an image fits the pixel limits.
fn largest_allowed_side(width: u32, height: u32, limits: ImageLimits) -> u32 {
    let mut side = width.max(height).min(MAX_ENCODED_SIDE);
    loop {
        let (scaled_width, scaled_height) = scaled_dimensions(width, height, side);
        if side == 0 || limits.allows_dimensions(scaled_width, scaled_height) {
            return side;
        }
        side = match limits.max_dimension {
            Some(max) if side > max => max,
            _ => side - (side / 256).max(1),
        };
    }
}

/// Whether the smooth resize filter stays within [`MAX_WORKING_BYTES`]. It first builds an
/// image of the old width and the new height with 16 bytes per pixel.
fn can_use_smooth_filter(width: u32, height: u32, new_width: u32, new_height: u32) -> bool {
    let source = u64::from(width) * u64::from(height) * 4;
    let intermediate = u64::from(width) * u64::from(new_height) * 16;
    let result = u64::from(new_width) * u64::from(new_height) * 4;
    source + intermediate + result <= MAX_WORKING_BYTES
}

fn resize(image: &DynamicImage, new_width: u32, new_height: u32) -> DynamicImage {
    if can_use_smooth_filter(image.width(), image.height(), new_width, new_height) {
        image.resize_exact(new_width, new_height, FilterType::Triangle)
    } else {
        // Averages blocks of pixels and needs no memory besides the result.
        image.thumbnail_exact(new_width, new_height)
    }
}

/// Whether encoding as PNG stays within [`MAX_WORKING_BYTES`]. The encoder keeps up to two
/// compressed copies, each up to the size of the image, in buffers that double when
/// they grow.
fn can_encode_png(image: &DynamicImage) -> bool {
    image.as_bytes().len() as u64 * 7 <= MAX_WORKING_BYTES
}

/// Collects encoded data, and stops the encoder once there is more than `max_bytes`.
struct BoundedBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
    is_exceeded: bool,
}

impl Write for BoundedBuffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + data.len() > self.max_bytes {
            self.is_exceeded = true;
            return Err(std::io::Error::other("the encoded image is too large"));
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `encode`. Returns `None` when the result is larger than `max_bytes`.
fn encode_within(
    max_bytes: usize,
    encode: impl FnOnce(&mut BoundedBuffer) -> ImageResult<()>,
) -> Result<Option<Vec<u8>>, String> {
    let mut buffer = BoundedBuffer {
        bytes: Vec::new(),
        max_bytes,
        is_exceeded: false,
    };
    let result = encode(&mut buffer);
    if buffer.is_exceeded {
        return Ok(None);
    }
    result.map_err(|err| format!("it could not be converted: {err}"))?;
    Ok(Some(buffer.bytes))
}

/// Returns `None` when `bytes` are a readable image that already fits `limits`, or a
/// converted version otherwise.
///
/// Opaque images over a size limit become JPEG, which usually fits at full resolution.
/// Other conversions, and images with transparency, use PNG. Only the first frame of an
/// animation survives.
///
/// Content that is damaged or not a supported image format is an error at any size,
/// because providers reject it. So is an image that needs too much memory to decode.
fn fit_to_limits(
    bytes: &[u8],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<Option<ReencodedImage>, String> {
    let mime_type =
        sniff_image_mime(bytes).ok_or("its content is not a PNG, JPEG, WebP, or GIF image")?;
    let format = ImageFormat::from_mime_type(mime_type).ok_or(UNREADABLE)?;
    let not_decoded = |err: ImageError| {
        tracing::debug!(error = %err, "image attachment cannot be decoded");
        match err {
            ImageError::Limits(_) => TOO_MANY_PIXELS.to_owned(),
            _ => UNREADABLE.to_owned(),
        }
    };
    let stop_requested = || {
        if cancel.is_cancelled() {
            Err(STOPPED.to_owned())
        } else {
            Ok(())
        }
    };

    stop_requested()?;
    let input = decoder_input(bytes, format);
    let mut reader = ImageReader::with_format(Cursor::new(input.as_ref()), format);
    let mut decoder_limits = image::Limits::no_limits();
    decoder_limits.max_alloc = Some(match format {
        ImageFormat::Png => MAX_PNG_ROW_BYTES,
        _ => MAX_GIF_FRAME_BYTES,
    });
    reader.limits(decoder_limits);
    // This reads only the header.
    let mut decoder = reader.into_decoder().map_err(not_decoded)?;
    let (width, height) = decoder.dimensions();
    check_decoded_size(format, width, height, decoder.total_bytes())?;
    // Re-encoding drops EXIF metadata, so bake the camera rotation into the pixels.
    let orientation = decoder.orientation().map_err(not_decoded)?;
    #[cfg(test)]
    tests::DECODE_COUNT.with(|count| count.set(count.get() + 1));
    let has_end = has_proper_end(bytes, format);
    let expected_digest = if format == ImageFormat::Jpeg && !has_end {
        Some(digest_with_extra_jpeg_data(&input).ok_or(UNREADABLE)?)
    } else {
        None
    };
    stop_requested()?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(not_decoded)?;
    if expected_digest.is_some_and(|digest| digest != *Sha256::digest(image.as_bytes())) {
        return Err(UNREADABLE.into());
    }

    let is_within_size = bytes.len() <= limits.max_bytes && limits.allows_dimensions(width, height);
    if is_within_size && limits.mime_types.contains(&mime_type) && has_end {
        return Ok(None);
    }

    image.apply_orientation(orientation);
    let has_transparency =
        image.color().has_alpha() && image.pixels().any(|(_, _, pixel)| pixel.0[3] != u8::MAX);
    let mut image = if has_transparency {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    };

    let mut target_side = largest_allowed_side(image.width(), image.height(), limits);
    // Without a size problem, a lossless copy is likely to fit. A JPEG is not lossless
    // to begin with, and would only grow.
    let mut try_png = has_transparency || (is_within_size && format != ImageFormat::Jpeg);
    while target_side > 0 {
        stop_requested()?;
        let (new_width, new_height) = scaled_dimensions(image.width(), image.height(), target_side);
        if (new_width, new_height) != image.dimensions() {
            // Replaces the larger image, so that its memory is free for the encoder.
            image = resize(&image, new_width, new_height);
        }
        if try_png && can_encode_png(&image) {
            let png = encode_within(limits.max_bytes, |buffer| {
                image.write_with_encoder(PngEncoder::new(buffer))
            })?;
            if let Some(bytes) = png {
                return Ok(Some(ReencodedImage {
                    bytes,
                    mime_type: "image/png",
                }));
            }
        }
        if !has_transparency {
            try_png = false;
            for quality in JPEG_QUALITIES {
                stop_requested()?;
                let jpeg = encode_within(limits.max_bytes, |buffer| {
                    image.write_with_encoder(JpegEncoder::new_with_quality(buffer, quality))
                })?;
                if let Some(bytes) = jpeg {
                    return Ok(Some(ReencodedImage {
                        bytes,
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
    let key = FitKey {
        data_sha256: Sha256::digest(data).into(),
        limits,
    };
    let cache = || FIT_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(result) = cache().get(&key, Instant::now()) {
        return result;
    }

    let result = STANDARD
        .decode(data)
        .map_err(|_| UNREADABLE.to_owned())
        .and_then(|bytes| {
            Ok(match fit_to_limits(&bytes, limits, cancel)? {
                Some(converted) => FittedImage::Replaced {
                    size_bytes: converted.bytes.len() as u64,
                    mime_type: converted.mime_type,
                    data_base64: shale_core::encode_base64(&converted.bytes).into(),
                },
                None => FittedImage::Unchanged {
                    size_bytes: bytes.len() as u64,
                    mime_type: sniff_image_mime(&bytes).ok_or(UNREADABLE)?,
                },
            })
        });
    // A stopped attempt says nothing about the image.
    if !cancel.is_cancelled() {
        cache().insert(key, result.clone(), Instant::now());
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

/// Removes private data from an image that a tool returned, checks that it is readable
/// and fits it to `limits`, all as for an attached image.
fn prepare_tool_image(
    image: &ToolImage,
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<ToolImage, String> {
    let (bytes, _) = image.verify().map_err(|err| err.to_string())?;
    let cleaned = shale_core::encode_base64(&strip_image_metadata(&bytes)?.bytes);
    let prepared = match fit_image_data(&cleaned, limits, cancel)? {
        FittedImage::Unchanged { .. } => ToolImage::from_base64(&cleaned),
        FittedImage::Replaced { data_base64, .. } => ToolImage::from_base64(&data_base64),
    };
    prepared.map_err(|err| err.to_string())
}

/// Prepares every image of a tool result with [`prepare_tool_image`].
///
/// An image that cannot be cleaned or read is removed, and the reason takes the place of
/// its description. Returns the reasons.
pub(super) fn prepare_tool_output_images(
    output: &mut ToolCallOutput,
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Vec<String> {
    let mut omitted = Vec::new();
    let content = &mut output.content;
    output.parts.retain_mut(|part| {
        let ToolOutputPart::Image(image) = part else {
            return true;
        };
        let old_description = image.placeholder();
        let (is_kept, new_description) = match prepare_tool_image(image, limits, cancel) {
            Ok(prepared) => {
                *image = prepared;
                (true, image.placeholder())
            }
            Err(reason) => {
                let description = format!("[image: unavailable, {reason}]");
                omitted.push(reason);
                (false, description)
            }
        };
        if new_description != old_description {
            if content.contains(&old_description) {
                *content = content.replacen(&old_description, &new_description, 1);
            } else {
                // The text was shortened or edited.
                content.push('\n');
                content.push_str(&new_description);
            }
        }
        is_kept
    });
    omitted
}

/// Prepares the tool images in `history` that a request can carry, newest first, and
/// removes the others. Results stored by an import have not been checked before.
///
/// Returns one description per image that is unusable.
pub(super) fn prepare_history_tool_images(
    history: &mut [Message],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Vec<String> {
    let mut remaining = MAX_TOOL_IMAGES_PER_REQUEST;
    let mut omitted = Vec::new();
    let calls = history
        .iter_mut()
        .rev()
        .flat_map(|message| message.tool_calls.iter_mut().rev());
    for call in calls {
        let Some(output) = &mut call.output else {
            continue;
        };
        let total = output.images().count();
        if total > remaining {
            let mut kept = 0;
            output.parts.retain(|part| {
                let is_image = matches!(part, ToolOutputPart::Image(_));
                kept += usize::from(is_image);
                !is_image || kept <= remaining
            });
            output.content.push('\n');
            output
                .content
                .push_str(&hidden_images_note(total - remaining, total));
        }
        let reasons = prepare_tool_output_images(output, limits, cancel);
        if cancel.is_cancelled() {
            break;
        }
        omitted.extend(
            reasons
                .into_iter()
                .map(|reason| format!("Image from `{}` was not sent: {reason}", call.tool_name)),
        );
        remaining -= output.images().count();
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
        max_patches: None,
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

    fn cache_key(id: u16) -> FitKey {
        let mut data_sha256 = [0; 32];
        data_sha256[..2].copy_from_slice(&id.to_be_bytes());
        FitKey {
            data_sha256,
            limits: LIMITS,
        }
    }

    #[test]
    fn cache_keeps_entries_in_use_and_replaces_old_ones() {
        let mut cache = FitCache::new();
        let start = Instant::now();
        let count = MAX_CACHED_FITS as u16;
        for id in 0..=count {
            cache.insert(cache_key(id), Err(UNREADABLE.into()), start);
        }
        // One image too many costs only that image its entry, not all of them.
        assert_eq!(cache.entries.len(), MAX_CACHED_FITS);
        assert!((0..count).all(|id| cache.get(&cache_key(id), start).is_some()));
        assert!(cache.get(&cache_key(count), start).is_none());

        let later = start + CACHE_ENTRY_IN_USE;
        assert!(cache.get(&cache_key(0), later).is_some());
        cache.insert(cache_key(count), Err(UNREADABLE.into()), later);
        assert_eq!(cache.entries.len(), MAX_CACHED_FITS);
        assert!(cache.get(&cache_key(count), later).is_some());
        assert!(cache.get(&cache_key(0), later).is_some());
    }

    #[test]
    fn cached_image_data_is_bounded_and_does_not_push_out_verdicts() {
        let mut cache = FitCache::new();
        let start = Instant::now();
        let later = start + CACHE_ENTRY_IN_USE;
        let large: Arc<str> = "A".repeat(MAX_CACHED_FIT_BYTES / 2 + 1).into();
        let converted = || {
            Ok(FittedImage::Replaced {
                size_bytes: 1,
                mime_type: "image/png",
                data_base64: Arc::clone(&large),
            })
        };
        cache.insert(cache_key(0), Err(UNREADABLE.into()), start);
        cache.insert(cache_key(1), converted(), start);
        cache.insert(cache_key(2), converted(), start);
        assert!(cache.entries.contains_key(&cache_key(1)));
        assert!(!cache.entries.contains_key(&cache_key(2)));

        cache.insert(cache_key(2), converted(), later);
        assert!(!cache.entries.contains_key(&cache_key(1)));
        assert!(cache.entries.contains_key(&cache_key(2)));
        assert!(cache.entries.contains_key(&cache_key(0)));
        assert_eq!(cache.bytes, large.len());
    }

    /// A PNG with a valid header and almost no picture data.
    fn png_header_only(width: u32, height: u32, bit_depth: u8, color_type: u8) -> Vec<u8> {
        fn chunk(png: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
            let checked = [name.as_slice(), data].concat();
            let mut crc = u32::MAX;
            for byte in &checked {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xEDB8_8320 * (crc & 1));
                }
            }
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            png.extend_from_slice(&checked);
            png.extend_from_slice(&(!crc).to_be_bytes());
        }
        let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
        header.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &header);
        chunk(&mut png, b"IDAT", &[0x78, 0x9C]);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    /// A tiny file can announce a picture that needs gigabytes.
    #[test]
    fn images_with_huge_dimensions_are_left_out_before_decoding() {
        const GRAY: u8 = 0;
        const RGBA: u8 = 6;
        let cancel = CancellationToken::new();
        for (width, height, bit_depth, color_type) in [
            (536_870_912, 1, 1, GRAY),
            (1, 536_870_912, 1, GRAY),
            (23_170, 23_170, 1, GRAY),
            (i32::MAX as u32, i32::MAX as u32, 1, GRAY),
            // Under the pixel limit, but over the limit for the decoded size.
            (10_000, 9_000, 16, RGBA),
        ] {
            let png = png_header_only(width, height, bit_depth, color_type);
            assert!(png.len() < 100);
            for limits in [
                shale_providers::PORTABLE_IMAGE_LIMITS,
                shale_providers::image_limits(shale_core::ProviderKind::Ollama),
            ] {
                let err = fit_to_limits(&png, limits, &cancel).expect_err("too large");
                assert_eq!(err, TOO_MANY_PIXELS, "{width}x{height}");
            }
        }
        assert_eq!(DECODE_COUNT.with(Cell::get), 0);

        // The same file with a normal size gets as far as the decoder.
        let small = png_header_only(100, 100, 1, GRAY);
        let err = fit_to_limits(&small, LIMITS, &cancel).expect_err("no picture data");
        assert_eq!(err, UNREADABLE);
        assert_eq!(DECODE_COUNT.with(Cell::get), 1);
    }

    /// Only calculates sizes. Nothing here allocates an image.
    #[test]
    fn working_memory_is_limited_at_every_step() {
        let rgb = |width: u32, height: u32| u64::from(width) * u64::from(height) * 3;
        for (width, height) in [(12_000, 9_000), (8_064, 6_048), (7_680, 4_320)] {
            check_decoded_size(ImageFormat::Jpeg, width, height, rgb(width, height))
                .expect("a real photo or screenshot");
        }
        assert!(check_decoded_size(ImageFormat::Png, 120_000_001, 1, 1).is_err());
        assert!(check_decoded_size(ImageFormat::Png, 1, 1, MAX_DECODED_IMAGE_BYTES + 1).is_err());
        // Below the pixel limit, but the decoder needs too much on top of the result.
        assert!(
            check_decoded_size(ImageFormat::WebP, 11_000, 10_000, rgb(11_000, 10_000)).is_err()
        );

        // 24 MP photos use the smooth filter.
        assert!(can_use_smooth_filter(6_000, 4_000, 5_000, 3_333));
        // The intermediate image alone would need 1.8 GB.
        assert!(!can_use_smooth_filter(120_000_000, 1, 8_000, 1));
        assert!(!can_use_smooth_filter(12_000, 10_000, 9_000, 7_500));
    }

    #[test]
    fn patch_limit_shrinks_images_that_are_small_in_bytes() {
        use shale_core::ProviderKind;

        for kind in [
            ProviderKind::OpenAi,
            ProviderKind::OpenAiCompatible,
            ProviderKind::OpenRouter,
        ] {
            let limits = shale_providers::image_limits(kind);
            assert!(limits.allows_dimensions(6_400, 4_800), "exactly 30,000");
            assert!(!limits.allows_dimensions(6_401, 4_800));
            for (width, height) in [
                (7_680, 4_320),
                (8_000, 5_000),
                (8_064, 6_048),
                (100_000, 900),
            ] {
                assert!(!limits.allows_dimensions(width, height));
                let side = largest_allowed_side(width, height, limits);
                let (new_width, new_height) = scaled_dimensions(width, height, side);
                assert!(limits.allows_dimensions(new_width, new_height), "{kind:?}");
                // One percent more would be over the limit.
                let (new_width, new_height) = scaled_dimensions(width, height, side + side / 100);
                assert!(!limits.allows_dimensions(new_width, new_height), "{side}");
            }
        }

        let limits = ImageLimits {
            max_patches: Some(100),
            max_dimension: None,
            ..LIMITS
        };
        let png = encoded(&DynamicImage::new_rgb8(480, 320), ImageFormat::Png);
        assert!(png.len() < limits.max_bytes);
        let mut att = attachment("screenshot.png", "image/png", &png);
        fit(&mut att, limits).expect("fits");
        let image = image::load_from_memory(&decoded(&att)).expect("decodable");
        assert!(limits.allows_dimensions(image.width(), image.height()));
        assert!(image.width() > 350, "shrunk no more than needed");
    }

    /// The decoder repeats its work on these segments for each later segment.
    #[test]
    fn extended_xmp_segments_of_a_jpeg_are_not_given_to_the_decoder() {
        let name = b"http://ns.adobe.com/xmp/extension/\0";
        let mut segment = vec![0xFF, 0xE1];
        segment.extend_from_slice(&(2 + name.len() as u16 + 40).to_be_bytes());
        segment.extend_from_slice(name);
        segment.extend_from_slice(&[0; 40]);
        let mut metadata = segment.repeat(2_000);
        metadata.extend_from_slice(&[0xFF, 0xFE, 0, 2].repeat(100_000));
        let mut jpeg = encoded(&gradient(), ImageFormat::Jpeg);
        jpeg.splice(2..2, metadata);

        let input = decoder_input(&jpeg, ImageFormat::Jpeg);
        assert_eq!(input.len(), jpeg.len());
        assert!(!input.windows(name.len()).any(|window| window == name));
        let limits = ImageLimits {
            max_bytes: jpeg.len(),
            ..LIMITS
        };
        let fitted = fit_to_limits(&jpeg, limits, &CancellationToken::new());
        assert!(fitted.expect("readable").is_none(), "sent as it is");
    }

    #[test]
    fn jpeg_that_lacks_only_its_end_marker_is_kept() {
        let whole = encoded(&gradient(), ImageFormat::Jpeg);
        for missing in [1, 2] {
            let mut att = attachment("photo.jpg", "image/jpeg", &whole[..whole.len() - missing]);
            fit(&mut att, LIMITS).expect("the picture is complete");
            let bytes = decoded(&att);
            assert_eq!(att.mime_type, "image/jpeg");
            assert!(jpeg_has_end_marker(&bytes));
            let image = image::load_from_memory(&bytes).expect("decodable");
            assert_eq!(image.dimensions(), (64, 64));
        }
    }

    #[test]
    fn webp_that_announces_missing_metadata_is_kept() {
        let simple = encoded(&gradient(), ImageFormat::WebP);
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0".to_vec();
        // EXIF and XMP flags, then width and height minus one.
        webp.extend_from_slice(&[0x0C, 0, 0, 0, 63, 0, 0, 63, 0, 0]);
        webp.extend_from_slice(&simple[12..]);
        let riff_size = webp.len() as u32 - 8;
        webp[4..8].copy_from_slice(&riff_size.to_le_bytes());
        assert!(image::load_from_memory(&webp).is_err(), "decoder is strict");

        let mut att = attachment("photo.webp", "image/webp", &webp);
        fit(&mut att, LIMITS).expect("readable");
        assert_eq!(decoded(&att), webp);
    }

    fn tool_output(images: &[Vec<u8>]) -> ToolCallOutput {
        let images: Vec<ToolImage> = images
            .iter()
            .map(|bytes| ToolImage::from_base64(&STANDARD.encode(bytes)).expect("image"))
            .collect();
        ToolCallOutput {
            content: images
                .iter()
                .map(ToolImage::placeholder)
                .collect::<Vec<_>>()
                .join("\n"),
            is_error: false,
            structured_content: None,
            parts: images.into_iter().map(ToolOutputPart::Image).collect(),
        }
    }

    #[test]
    fn tool_images_are_cleaned_checked_and_shrunk() {
        let jpeg = encoded(&gradient(), ImageFormat::Jpeg);
        let comment = b"\xFF\xFE\x00\x0Ctaken here";
        let private = [&jpeg[..2], comment, &jpeg[2..]].concat();
        let damaged = noise_png(64, 64, 255)[..200].to_vec();
        let large = encoded(
            &DynamicImage::ImageLuma8(image::GrayImage::new(800, 200)),
            ImageFormat::Png,
        );
        let mut output = tool_output(&[private, damaged, large]);

        let omitted = prepare_tool_output_images(&mut output, LIMITS, &CancellationToken::new());

        assert_eq!(omitted.len(), 1);
        let images: Vec<&ToolImage> = output.images().collect();
        assert_eq!(images.len(), 2);
        let (clean, _) = images[0].verify().expect("readable");
        assert!(!clean.windows(5).any(|window| window == b"taken"));
        assert_eq!((images[1].width, images[1].height), (400, 100));
        // The text describes what the model gets.
        let lines: Vec<&str> = output.content.lines().collect();
        assert_eq!(lines[0], images[0].placeholder());
        assert!(
            lines[1].starts_with("[image: unavailable, "),
            "{}",
            lines[1]
        );
        assert_eq!(lines[2], images[1].placeholder());
    }

    #[test]
    fn stored_tool_images_beyond_the_request_limit_are_removed() {
        let conversation = ConversationId::new();
        let image = encoded(&gradient(), ImageFormat::Png);
        let mut history: Vec<Message> = (0..3)
            .map(|_| {
                let mut message = Message::user(conversation, None, "");
                let mut call =
                    shale_core::ToolCallRecord::pending("srv", "shot", serde_json::json!({}));
                call.output = Some(tool_output(&vec![image.clone(); 7]));
                message.tool_calls.push(call);
                message
            })
            .collect();

        let omitted = prepare_history_tool_images(&mut history, LIMITS, &CancellationToken::new());

        assert!(omitted.is_empty(), "{omitted:?}");
        let outputs: Vec<&ToolCallOutput> = history
            .iter()
            .filter_map(|message| message.tool_calls[0].output.as_ref())
            .collect();
        let counts: Vec<usize> = outputs.iter().map(|out| out.images().count()).collect();
        assert_eq!(counts, [2, 7, 7]);
        assert!(outputs[0].content.contains("5 of 7 images"));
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
