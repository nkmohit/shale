//! Checks that image attachments are readable and fits them to provider limits by
//! re-encoding or downscaling them.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{
    DynamicImage, GenericImageView as _, ImageDecoder, ImageEncoder as _, ImageError, ImageFormat,
    ImageReader, ImageResult,
};
use sha2::{Digest as _, Sha256};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, ImageUsage, Message, ProviderKind, RequestLimits,
    Role, ToolCallOutput, ToolCallRecord, ToolImage, ToolOutputPart, hidden_images_note,
    sniff_image_mime,
};
use shale_providers::{
    ChatRequest, ImageLimits, MAX_TOOL_IMAGE_BASE64_PER_REQUEST, MAX_TOOL_IMAGES_PER_REQUEST,
};
use tokio_util::sync::CancellationToken;

use super::foreign_image::ForeignFormat;
use super::image_metadata::{clean_icc_profile, strip_image_metadata};
use super::system_codec;

const MIB: u64 = 1024 * 1024;

/// Largest image that is decoded. A small file can announce any size, so this is checked
/// against the header. Phone photos of 108 megapixels fit.
const MAX_IMAGE_PIXELS: u64 = 120_000_000;

/// Largest decoded pixel buffer.
pub(super) const MAX_DECODED_IMAGE_BYTES: u64 = 512 * MIB;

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

/// How long the conversion of one attached file may take. Large scans need a few seconds, but a
/// crafted file could keep a decoder busy for hours.
const CONVERSION_TIME_LIMIT: Duration = Duration::from_secs(30);

/// How many decoders of the operating system may run at a time. They cannot be stopped, so without
/// a limit, each crafted file that hangs one would cost another thread and its memory.
const MAX_SYSTEM_DECODERS: usize = 2;

/// Part of a request limit that is freed at once when images have to be left out: a quarter.
const OMISSION_STEP_DIVISOR: usize = 4;

/// Bounds of [`FitCache`]. Most entries are a verdict without image data.
const MAX_CACHED_FITS: usize = 4096;
const MAX_CACHED_FIT_BYTES: usize = 64 * 1024 * 1024;

/// How long a cached entry is safe from being replaced after its last use.
const CACHE_ENTRY_IN_USE: Duration = Duration::from_secs(5 * 60);

const UNREADABLE: &str =
    "Shale could not read it (damaged or incomplete, or an unsupported variant of its format)";
const TOO_MANY_PIXELS: &str = "it has too many pixels";
const STOPPED: &str = "the turn was stopped";
const EXPORT_HINT: &str = "Export it as PNG or JPEG and attach that.";

/// Width and height of a picture in pixels, before and after it was made smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SizeChange {
    pub(super) from: (u32, u32),
    pub(super) to: (u32, u32),
}

/// An image that was made smaller to fit the limits of a provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct SmallerImage {
    pub(super) id: AttachmentId,
    pub(super) name: String,
    pub(super) change: SizeChange,
}

/// A decoded, upright picture.
struct Picture {
    image: DynamicImage,
    /// Width and height in the file. The system decoders can return a smaller picture.
    original_size: (u32, u32),
    /// Describes the RGB values of `image`, unless they are sRGB.
    icc_profile: Option<Vec<u8>>,
}

/// A re-encoded image and its MIME type.
#[derive(Debug)]
pub(super) struct ReencodedImage {
    pub(super) bytes: Vec<u8>,
    mime_type: &'static str,
    /// Set when the image has fewer pixels than the original.
    pub(super) size_change: Option<SizeChange>,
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
        size_change: Option<SizeChange>,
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

/// Most memory the TIFF decoder may use besides the result: a copy of the picture, which has
/// a fourth channel if it is CMYK, and compressed strips and metadata.
fn tiff_buffer_bytes(decoded_bytes: u64) -> u64 {
    (decoded_bytes / 3).saturating_mul(4) + 64 * MIB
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
        ImageFormat::Tiff => tiff_buffer_bytes(decoded_bytes),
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

/// Runs `decode`, or returns `None` if it panics. A decoder that panics on a damaged picture
/// must not fail the turn, because every later turn would replay the picture.
pub(super) fn catch_decoder_panic<T>(decode: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)).ok()
}

fn not_decoded(err: ImageError) -> String {
    tracing::debug!(error = %err, "image attachment cannot be decoded");
    match err {
        ImageError::Limits(_) => TOO_MANY_PIXELS.to_owned(),
        _ => UNREADABLE.to_owned(),
    }
}

fn stop_requested(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err(STOPPED.to_owned())
    } else {
        Ok(())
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
/// because providers reject it. So is an image that needs too much memory to decode.
fn fit_to_limits(
    bytes: &[u8],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<Option<ReencodedImage>, String> {
    let mime_type =
        sniff_image_mime(bytes).ok_or("its content is not a PNG, JPEG, WebP, or GIF image")?;
    let format = ImageFormat::from_mime_type(mime_type).ok_or(UNREADABLE)?;

    stop_requested(cancel)?;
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
    let icc_profile = rgb_profile(&mut decoder);
    #[cfg(test)]
    tests::DECODE_COUNT.with(|count| count.set(count.get() + 1));
    let has_end = has_proper_end(bytes, format);
    let expected_digest = if format == ImageFormat::Jpeg && !has_end {
        Some(digest_with_extra_jpeg_data(&input).ok_or(UNREADABLE)?)
    } else {
        None
    };
    stop_requested(cancel)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(not_decoded)?;
    if expected_digest.is_some_and(|digest| digest != *Sha256::digest(image.as_bytes())) {
        return Err(UNREADABLE.into());
    }

    let is_within_size = bytes.len() <= limits.max_bytes && limits.allows_dimensions(width, height);
    if is_within_size && limits.mime_types.contains(&mime_type) && has_end {
        return Ok(None);
    }

    image.apply_orientation(orientation);
    // Without a size problem, a lossless copy is likely to fit. A JPEG is not lossless
    // to begin with, and would only grow.
    let prefer_png = is_within_size && format != ImageFormat::Jpeg;
    let picture = Picture {
        original_size: image.dimensions(),
        image,
        icc_profile,
    };
    encode_to_fit(picture, limits, prefer_png, cancel).map(Some)
}

/// The cleaned color profile of a picture with RGB colors. Re-encoded pictures are stored as RGB,
/// so the profile of a grayscale or CMYK picture does not apply to them.
fn rgb_profile(decoder: &mut impl ImageDecoder) -> Option<Vec<u8>> {
    if !decoder.color_type().has_color() {
        return None;
    }
    // Without its profile, a picture only looks slightly different, so a damaged one is no error.
    let profile = decoder.icc_profile().ok().flatten()?;
    if profile.get(16..20) != Some(b"RGB ".as_slice()) {
        return None;
    }
    clean_icc_profile(&profile)
}

/// Encodes `picture` within `limits`, at a smaller size if it does not fit otherwise.
///
/// Transparent images are always stored as PNG. Opaque ones become JPEG, unless
/// `prefer_png` is set and a PNG fits at full size.
fn encode_to_fit(
    picture: Picture,
    limits: ImageLimits,
    prefer_png: bool,
    cancel: &CancellationToken,
) -> Result<ReencodedImage, String> {
    let Picture {
        image,
        original_size,
        icc_profile,
    } = picture;
    // The profile of a printer can take megabytes, which would leave no room for the picture.
    let icc_profile = icc_profile.filter(|profile| profile.len() <= limits.max_bytes / 4);
    let has_transparency =
        image.color().has_alpha() && image.pixels().any(|(_, _, pixel)| pixel.0[3] != u8::MAX);
    let mut image = if has_transparency {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    };

    let mut target_side = largest_allowed_side(image.width(), image.height(), limits);
    let mut try_png = has_transparency || prefer_png;
    while target_side > 0 {
        stop_requested(cancel)?;
        let (new_width, new_height) = scaled_dimensions(image.width(), image.height(), target_side);
        if (new_width, new_height) != image.dimensions() {
            // Replaces the larger image, so that its memory is free for the encoder.
            image = resize(&image, new_width, new_height);
        }
        let size_change = (image.dimensions() != original_size).then(|| SizeChange {
            from: original_size,
            to: image.dimensions(),
        });
        if try_png && can_encode_png(&image) {
            let png = encode_within(limits.max_bytes, |buffer| {
                let mut encoder = PngEncoder::new(buffer);
                if let Some(profile) = &icc_profile {
                    // Without its profile, a picture only looks slightly different.
                    let _ = encoder.set_icc_profile(profile.clone());
                }
                image.write_with_encoder(encoder)
            })?;
            if let Some(bytes) = png {
                return Ok(ReencodedImage {
                    bytes,
                    mime_type: "image/png",
                    size_change,
                });
            }
        }
        if !has_transparency {
            try_png = false;
            for quality in JPEG_QUALITIES {
                stop_requested(cancel)?;
                let jpeg = encode_within(limits.max_bytes, |buffer| {
                    let mut encoder = JpegEncoder::new_with_quality(buffer, quality);
                    if let Some(profile) = &icc_profile {
                        let _ = encoder.set_icc_profile(profile.clone());
                    }
                    image.write_with_encoder(encoder)
                })?;
                if let Some(bytes) = jpeg {
                    return Ok(ReencodedImage {
                        bytes,
                        mime_type: "image/jpeg",
                        size_change,
                    });
                }
            }
        }
        target_side = (f64::from(target_side) * SHRINK_STEP) as u32;
    }
    Err("it could not be made small enough".into())
}

/// Gives the bytes of a file to a decoder, and fails once `cancel` is triggered. Decoders have
/// no way to stop them, but they stop when they cannot read on.
struct StoppableReader<'a> {
    file: Cursor<&'a [u8]>,
    cancel: &'a CancellationToken,
    calls: u32,
}

impl<'a> StoppableReader<'a> {
    /// Some decoders read single bytes, so the token is not checked for each call.
    const CALLS_PER_CHECK: u32 = 64;

    fn new(bytes: &'a [u8], cancel: &'a CancellationToken) -> Self {
        Self {
            file: Cursor::new(bytes),
            cancel,
            calls: 0,
        }
    }

    fn check(&mut self) -> io::Result<()> {
        self.calls = (self.calls + 1) % Self::CALLS_PER_CHECK;
        if self.calls == 0 && self.cancel.is_cancelled() {
            return Err(io::Error::other(STOPPED));
        }
        Ok(())
    }
}

impl Read for StoppableReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.file.read(buffer)
    }
}

impl BufRead for StoppableReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.check()?;
        self.file.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.file.consume(amount);
    }
}

impl Seek for StoppableReader<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

/// Why a BMP or TIFF cannot be converted. Valid files can use one of many features that the
/// decoder lacks, such as a color palette or YCbCr colors in a TIFF.
fn not_converted(err: ImageError) -> String {
    if matches!(err, ImageError::Unsupported(_)) {
        tracing::debug!(error = %err, "image attachment uses an unsupported feature");
        return format!("it uses colors or a compression that Shale cannot read. {EXPORT_HINT}");
    }
    match not_decoded(err) {
        reason if reason == UNREADABLE => format!("{reason}. {EXPORT_HINT}"),
        reason => reason,
    }
}

/// Decodes a BMP or TIFF, of which only the first page is used, and encodes it for storage.
fn convert_uncompressed(
    bytes: &[u8],
    format: ImageFormat,
    cancel: &CancellationToken,
) -> Result<ReencodedImage, String> {
    let reader = || ImageReader::with_format(StoppableReader::new(bytes, cancel), format);
    let mut header_reader = reader();
    header_reader.no_limits();
    let (width, height, decoded_bytes) = {
        let decoder = header_reader.into_decoder().map_err(not_converted)?;
        let (width, height) = decoder.dimensions();
        (width, height, decoder.total_bytes())
    };
    check_decoded_size(format, width, height, decoded_bytes)?;

    let mut reader = reader();
    let mut decoder_limits = image::Limits::no_limits();
    if format == ImageFormat::Tiff {
        decoder_limits.max_alloc = Some(tiff_buffer_bytes(decoded_bytes));
    }
    reader.limits(decoder_limits);
    let mut decoder = reader.into_decoder().map_err(not_converted)?;
    let orientation = decoder.orientation().map_err(not_converted)?;
    // Scans are often in Adobe RGB or Display P3, and look different without their profile.
    let icc_profile = rgb_profile(&mut decoder);
    let mut image = DynamicImage::from_decoder(decoder).map_err(not_converted)?;
    image.apply_orientation(orientation);
    let picture = Picture {
        original_size: image.dimensions(),
        image,
        icc_profile,
    };
    encode_to_fit(
        picture,
        shale_providers::PORTABLE_IMAGE_LIMITS,
        true,
        cancel,
    )
}

/// Runs `work` on a thread of its own and waits for it no longer than `limit`.
///
/// After that, the token given to `work` is triggered. The decoders of the operating system
/// cannot be stopped, so their thread may go on for a while, but nobody waits for it.
fn within_time_limit<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&CancellationToken) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("image-conversion".into())
        .spawn(move || {
            // Fails only when nobody waits any longer.
            let _ = sender.send(work(&worker_cancel));
        })
        .map_err(|err| format!("the conversion could not be started: {err}"))?;
    match receiver.recv_timeout(limit) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancel.cancel();
            Err(format!(
                "converting it took longer than {} seconds. {EXPORT_HINT}",
                limit.as_secs()
            ))
        }
        // The decoder panicked.
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(format!("{UNREADABLE}. {EXPORT_HINT}")),
    }
}

/// Counts the running decoders of the operating system, including those that nobody waits for.
struct DecoderSlots {
    /// When each running decoder was started.
    started: Mutex<Vec<Instant>>,
    freed: Condvar,
}

static SYSTEM_DECODERS: DecoderSlots = DecoderSlots::new();

impl DecoderSlots {
    const fn new() -> Self {
        Self {
            started: Mutex::new(Vec::new()),
            freed: Condvar::new(),
        }
    }

    /// Waits for a free slot. Returns `None` once all slots are taken by decoders that have run
    /// for longer than `time_limit`, because those may never end.
    fn acquire(&'static self, time_limit: Duration) -> Option<DecoderSlot> {
        let mut started = self.started.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if started.len() < MAX_SYSTEM_DECODERS {
                let started_at = Instant::now();
                started.push(started_at);
                return Some(DecoderSlot {
                    slots: self,
                    started_at,
                });
            }
            let newest = started.iter().max()?;
            let time_left = time_limit.saturating_sub(newest.elapsed());
            if time_left.is_zero() {
                return None;
            }
            started = self
                .freed
                .wait_timeout(started, time_left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Permission to run one decoder of the operating system. Dropping it frees the slot.
struct DecoderSlot {
    slots: &'static DecoderSlots,
    started_at: Instant,
}

impl Drop for DecoderSlot {
    fn drop(&mut self) {
        let mut started = self
            .slots
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = started.iter().position(|at| *at == self.started_at) {
            started.swap_remove(index);
        }
        drop(started);
        self.slots.freed.notify_one();
    }
}

/// Turns a picture that no provider reads into a PNG or JPEG that all of them accept.
///
/// The result is made from the pixels and the color profile alone, so it has no other metadata
/// of the original.
///
/// # Errors
/// Returns what to tell the user when the picture is damaged or too large, when this system
/// cannot read its format, or when the conversion takes too long.
pub(super) fn convert_foreign_image(
    bytes: Vec<u8>,
    format: ForeignFormat,
) -> Result<ReencodedImage, String> {
    let cannot_be_sent =
        |reason: String| format!("{} image cannot be sent: {reason}", format.name());
    let decoder_slot = match format {
        ForeignFormat::Bmp | ForeignFormat::Tiff => None,
        ForeignFormat::Heic | ForeignFormat::Avif => {
            let slot = SYSTEM_DECODERS
                .acquire(CONVERSION_TIME_LIMIT)
                .ok_or_else(|| {
                    cannot_be_sent(format!(
                        "earlier conversions are stuck, so no other can start until they end or \
                         Shale is restarted. {EXPORT_HINT}"
                    ))
                })?;
            Some(slot)
        }
    };
    within_time_limit(CONVERSION_TIME_LIMIT, move |cancel| match format {
        ForeignFormat::Bmp => convert_uncompressed(&bytes, ImageFormat::Bmp, cancel),
        ForeignFormat::Tiff => convert_uncompressed(&bytes, ImageFormat::Tiff, cancel),
        // Photos are compressed with loss already, and a PNG of one would be many times larger.
        ForeignFormat::Heic | ForeignFormat::Avif => {
            let decoded = system_codec::decode(&bytes, format, MAX_IMAGE_PIXELS);
            // The rest can be stopped, so it needs no slot.
            drop(decoder_slot);
            let decoded = decoded?;
            let picture = Picture {
                image: decoded.image,
                original_size: decoded.original_size,
                icc_profile: None,
            };
            encode_to_fit(
                picture,
                shale_providers::PORTABLE_IMAGE_LIMITS,
                false,
                cancel,
            )
        }
    })
    .map_err(cannot_be_sent)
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
            let fitted = catch_decoder_panic(|| fit_to_limits(&bytes, limits, cancel))
                .unwrap_or_else(|| Err(UNREADABLE.to_owned()))?;
            Ok(match fitted {
                Some(converted) => FittedImage::Replaced {
                    size_bytes: converted.bytes.len() as u64,
                    mime_type: converted.mime_type,
                    size_change: converted.size_change,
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
/// Returns the change when the image was made smaller.
///
/// # Errors
/// Returns the reason when the image has no data, is damaged, has an unsupported format,
/// or cannot be made to fit, or when `cancel` was triggered. The attachment is unchanged
/// then.
pub(super) fn fit_image_attachment(
    attachment: &mut Attachment,
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<Option<SizeChange>, String> {
    if attachment.kind != AttachmentKind::Image {
        return Ok(None);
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
            Ok(None)
        }
        FittedImage::Replaced {
            size_bytes,
            mime_type,
            data_base64,
            size_change,
        } => {
            attachment.size_bytes = size_bytes;
            attachment.mime_type = mime_type.to_owned();
            attachment.data_base64 = Some(data_base64.as_ref().to_owned());
            Ok(size_change)
        }
    }
}

/// Fits attachments of a new message before it is stored, so that later turns do not
/// have to shrink them again. An image that cannot be fitted is kept as it is, and
/// [`fit_history_images`] reports it when the request is built.
///
/// Returns the images that were made smaller.
pub(super) fn fit_new_attachments(attachments: &mut [Attachment]) -> Vec<SmallerImage> {
    let never_cancelled = CancellationToken::new();
    let mut smaller = Vec::new();
    for attachment in attachments {
        match fit_image_attachment(
            attachment,
            shale_providers::PORTABLE_IMAGE_LIMITS,
            &never_cancelled,
        ) {
            Ok(change) => smaller.extend(change.map(|change| SmallerImage {
                id: attachment.id,
                name: attachment.name.clone(),
                change,
            })),
            Err(reason) => {
                tracing::warn!(attachment_id = %attachment.id, reason, "could not fit new image");
            }
        }
    }
    smaller
}

/// Text of the notification for images that were made smaller.
pub(super) fn smaller_images_notice(smaller: &[SmallerImage]) -> String {
    const MAX_NAMED: usize = 3;
    let mut parts: Vec<String> = smaller
        .iter()
        .take(MAX_NAMED)
        .map(|image| {
            let SizeChange { from, to } = image.change;
            format!(
                "`{}`, {} x {} to {} x {}",
                image.name, from.0, from.1, to.0, to.1
            )
        })
        .collect();
    if smaller.len() > MAX_NAMED {
        parts.push(format!("{} more", smaller.len() - MAX_NAMED));
    }
    parts.join("; ")
}

/// An image that was left out of a request because of the limits for the whole request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OmittedImage {
    pub(super) id: AttachmentId,
    pub(super) name: String,
}

/// The images of `history` that are part of a request. Images of other roles are never sent.
pub(super) fn sent_images(history: &[Message]) -> ImageUsage {
    history
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| &message.attachments)
        .map(ImageUsage::of)
        .fold(ImageUsage::default(), ImageUsage::plus)
}

/// Replaces the oldest images of `history` by a short note, until the images and
/// `other_body_bytes` of other content are within `limits`.
///
/// Every turn replays all images of a conversation. Without this, a conversation that has
/// reached a limit could never be continued. Only the outgoing copy may be passed here.
///
/// More is left out than needed, up to the next quarter of the limit. Otherwise each new image
/// would push out one more old one, and with it change an early message. The prompt cache of a
/// provider covers only what is the same from the start, so it would never be used again. The
/// amount depends only on how far the conversation is over the limit, so that every turn comes
/// to the same images until the next step. The newest images are left out only when they have to.
pub(super) fn omit_oldest_images(
    history: &mut [Message],
    limits: RequestLimits,
    other_body_bytes: usize,
) -> Vec<OmittedImage> {
    let has_images = |message: &Message| {
        message.role == Role::User
            && message
                .attachments
                .iter()
                .any(|attachment| ImageUsage::of(attachment).images > 0)
    };
    let Some(newest) = history.iter().rposition(has_images) else {
        return Vec::new();
    };
    let sent = sent_images(history);
    let excess_images = limits
        .max_images
        .map_or(0, |max| sent.images.saturating_sub(max));
    let excess_bytes = limits.max_body_bytes.map_or(0, |max| {
        sent.body_bytes
            .saturating_add(other_body_bytes)
            .saturating_sub(max)
    });
    let in_steps = |excess: usize, limit: Option<usize>| {
        let step = limit.map_or(1, |max| (max / OMISSION_STEP_DIVISOR).max(1));
        excess.div_ceil(step).saturating_mul(step)
    };
    let target_images = in_steps(excess_images, limits.max_images);
    let target_bytes = in_steps(excess_bytes, limits.max_body_bytes);

    let mut left_out = ImageUsage::default();
    let mut omitted = Vec::new();
    for (index, message) in history.iter_mut().enumerate() {
        if message.role != Role::User {
            continue;
        }
        let (enough_images, enough_bytes) = if index == newest {
            (excess_images, excess_bytes)
        } else {
            (target_images, target_bytes)
        };
        let content = &mut message.content;
        message.attachments.retain(|attachment| {
            let usage = ImageUsage::of(attachment);
            let is_enough = left_out.images >= enough_images && left_out.body_bytes >= enough_bytes;
            if usage.images == 0 || is_enough {
                return true;
            }
            left_out = left_out.plus(usage);
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str(&format!("[image omitted: {}]", attachment.name));
            omitted.push(OmittedImage {
                id: attachment.id,
                name: attachment.name.clone(),
            });
            false
        });
    }
    omitted
}

/// Length of `value` as JSON, without building the JSON.
fn json_len(value: &impl serde::Serialize) -> usize {
    struct ByteCounter(usize);
    impl Write for ByteCounter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0 += data.len();
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    // Counting cannot fail, and the values passed here have only string keys.
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Images that tools returned, anywhere in `history`.
fn tool_images(history: &[Message]) -> impl Iterator<Item = &ToolImage> {
    history
        .iter()
        .flat_map(|message| &message.tool_calls)
        .filter_map(|call| call.output.as_ref())
        .flat_map(|output| output.images())
}

/// How many tool images a request with `history` carries at most.
pub(super) fn sent_tool_images(history: &[Message]) -> usize {
    tool_images(history)
        .count()
        .min(MAX_TOOL_IMAGES_PER_REQUEST)
}

/// [`json_len`] of `calls` without the images in their results.
fn tool_calls_len(calls: &[ToolCallRecord]) -> usize {
    calls
        .iter()
        .map(|call| {
            let has_images = |output: &ToolCallOutput| output.images().next().is_some();
            if !call.output.as_ref().is_some_and(has_images) {
                return json_len(call);
            }
            let mut call = call.clone();
            if let Some(output) = &mut call.output {
                output.parts.clear();
            }
            json_len(&call)
        })
        .sum()
}

/// Upper estimate of how much everything except attached images adds to a request body.
fn body_bytes_without_images(request: &ChatRequest) -> usize {
    /// JSON for the structure of the request, and for that of each message.
    const REQUEST_JSON_BYTES: usize = 64 * 1024;
    const MESSAGE_JSON_BYTES: usize = 1024;
    const MAX_TEXT_BASE64_BYTES: usize = shale_providers::MAX_INLINE_TEXT_BYTES.div_ceil(3) * 4;

    let messages = request.messages.iter().map(|message| {
        let attached_text: usize = message
            .attachments
            .iter()
            .filter(|attachment| attachment.kind != AttachmentKind::Image)
            .filter_map(|attachment| {
                let data = attachment.data_base64.as_ref()?;
                if attachment.has_pdf_data() {
                    Some(
                        data.trim()
                            .len()
                            .saturating_add(shale_core::DOCUMENT_JSON_BYTES),
                    )
                } else {
                    // Text is sent as plain JSON text. Its base64 form is a third longer, and escaped
                    // quotes and line breaks can add more than that.
                    Some(data.len().min(MAX_TEXT_BASE64_BYTES) * 2)
                }
            })
            .sum();
        MESSAGE_JSON_BYTES
            + json_len(&message.content)
            + json_len(&message.reasoning)
            // Some providers take the arguments as JSON inside of a JSON string.
            + tool_calls_len(&message.tool_calls) * 2
            + attached_text
    });
    let tool_images: usize = if request.supports_vision {
        tool_images(&request.messages)
            .map(|image| image.data_base64.len())
            .sum()
    } else {
        0
    };
    REQUEST_JSON_BYTES
        + tool_images.min(MAX_TOOL_IMAGE_BASE64_PER_REQUEST)
        + messages.sum::<usize>()
        + json_len(&request.params)
        + json_len(&request.tools)
        + json_len(&request.replay_state)
}

/// Leaves the oldest images out of `request` until its body is within `limits`.
///
/// Call it for every round of a turn, because tool results make the request grow.
pub(super) fn fit_request(request: &mut ChatRequest, limits: RequestLimits) -> Vec<OmittedImage> {
    if limits.max_body_bytes.is_none() || sent_images(&request.messages).images == 0 {
        return Vec::new();
    }
    let other_body_bytes = body_bytes_without_images(request);
    // The number of images was limited before they were fitted.
    let limits = RequestLimits {
        max_images: None,
        ..limits
    };
    omit_oldest_images(&mut request.messages, limits, other_body_bytes)
}

/// Text of the notification for images that the request limits of `provider` left out.
pub(super) fn left_out_images_notice(
    omitted: &[OmittedImage],
    limits: RequestLimits,
    provider: ProviderKind,
) -> String {
    const MAX_NAMED: usize = 5;
    let mut names: Vec<String> = omitted
        .iter()
        .take(MAX_NAMED)
        .map(|image| format!("`{}`", image.name))
        .collect();
    if omitted.len() > MAX_NAMED {
        names.push(format!("{} more", omitted.len() - MAX_NAMED));
    }
    let allowed: Vec<String> = [
        limits
            .max_images
            .map(|count| shale_ui::theme::count_label(count as u64, "image", "images")),
        limits
            .max_body_bytes
            .map(|bytes| format!("{} MB", bytes / 1_000_000)),
    ]
    .into_iter()
    .flatten()
    .collect();
    format!(
        "Shale sends at most {} in one request to {}, so the oldest images are no longer sent: \
         {}. They stay in the conversation.",
        allowed.join(" and "),
        provider.display_name(),
        names.join(", ")
    )
}

/// What [`fit_history_images`] did.
#[derive(Debug, Default)]
pub(super) struct FittedHistory {
    /// One description for each image that was left out.
    pub(super) omitted: Vec<String>,
    /// The images that were made smaller, also when an earlier turn already did so.
    pub(super) smaller: Vec<SmallerImage>,
}

/// Fits every image replayed in `history` to the limits of the active provider.
///
/// An image that cannot be fitted is replaced by a note in its message. Sending it
/// would fail this turn and every later turn of the conversation.
///
/// Returns early when `cancel` is triggered. The history is then only partly fitted and
/// must not be sent.
pub(super) fn fit_history_images(
    history: &mut [Message],
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> FittedHistory {
    let mut omitted = Vec::new();
    let mut smaller = Vec::new();
    for message in history {
        // Generated pictures are never sent.
        if message.role == Role::Assistant {
            continue;
        }
        let mut notes = Vec::new();
        message.attachments.retain_mut(|attachment| {
            match fit_image_attachment(attachment, limits, cancel) {
                Ok(change) => {
                    smaller.extend(change.map(|change| SmallerImage {
                        id: attachment.id,
                        name: attachment.name.clone(),
                        change,
                    }));
                    true
                }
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
    FittedHistory { omitted, smaller }
}

/// Removes private data from an image that a tool returned, checks that it is readable
/// and fits it to `limits`, all as for an attached image.
fn prepare_tool_image(
    image: &ToolImage,
    limits: ImageLimits,
    cancel: &CancellationToken,
) -> Result<(ToolImage, Option<SizeChange>), String> {
    let (bytes, _) = image.verify().map_err(|err| err.to_string())?;
    let cleaned = shale_core::encode_base64(&strip_image_metadata(&bytes)?.bytes);
    let (prepared, change) = match fit_image_data(&cleaned, limits, cancel)? {
        FittedImage::Unchanged { .. } => (ToolImage::from_base64(&cleaned), None),
        FittedImage::Replaced {
            data_base64,
            size_change,
            ..
        } => (ToolImage::from_base64(&data_base64), size_change),
    };
    Ok((prepared.map_err(|err| err.to_string())?, change))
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
            Ok((prepared, change)) => {
                *image = prepared;
                let mut description = image.placeholder();
                if let Some(SizeChange {
                    from: (width, height),
                    ..
                }) = change
                {
                    description.push_str(&format!(" (made smaller from {width}x{height})"));
                }
                (true, description)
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
    use shale_core::{ConversationId, ModelParams};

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

    fn fit(attachment: &mut Attachment, limits: ImageLimits) -> Result<Option<SizeChange>, String> {
        fit_image_attachment(attachment, limits, &CancellationToken::new())
    }

    fn fit_history(history: &mut [Message], limits: ImageLimits) -> Vec<String> {
        fit_history_images(history, limits, &CancellationToken::new()).omitted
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
            blob_sha256: None,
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
        let change = fit(&mut att, LIMITS).expect("fits");
        let image = image::load_from_memory(&decoded(&att)).expect("decodable");
        assert_eq!((image.width(), image.height()), (5, 400));
        let expected = SizeChange {
            from: (10, 800),
            to: (5, 400),
        };
        assert_eq!(change, Some(expected));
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
        assert_eq!(fit(&mut att, LIMITS), Ok(None), "not made smaller");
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

        let stopped = fit_history_images(&mut history, LIMITS, &cancel);
        assert!(stopped.omitted.is_empty() && stopped.smaller.is_empty());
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
                size_change: None,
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
        assert_eq!(
            lines[2],
            format!("{} (made smaller from 800x200)", images[1].placeholder())
        );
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

    fn request_with(messages: Vec<Message>) -> ChatRequest {
        ChatRequest::new("model", messages, ModelParams::default())
    }

    fn user_message(text: &str, images: &[&str]) -> Message {
        let mut message = Message::user(ConversationId::new(), None, text);
        message.attachments = images
            .iter()
            .map(|name| attachment(name, "image/png", &[7; 3_000]))
            .collect();
        message
    }

    fn image_limit(max_images: usize) -> RequestLimits {
        RequestLimits {
            max_images: Some(max_images),
            max_body_bytes: None,
        }
    }

    /// Changing an early message makes the prompt cache of the provider useless.
    #[test]
    fn a_growing_conversation_rarely_changes_what_was_sent_before() {
        const MAX_IMAGES: usize = 20;
        const TURNS: usize = 60;
        let all: Vec<Message> = (0..TURNS)
            .map(|turn| user_message("look", &[&format!("{turn}.png")]))
            .collect();
        let one_image = sent_images(&all[..1]).body_bytes;
        let by_size = RequestLimits {
            max_images: None,
            max_body_bytes: Some(one_image * MAX_IMAGES),
        };
        for limits in [image_limit(MAX_IMAGES), by_size] {
            let mut previous: Vec<Message> = Vec::new();
            let mut changes = 0;
            for turn in 1..=TURNS {
                let mut history = all[..turn].to_vec();
                omit_oldest_images(&mut history, limits, 0);
                let kept = sent_images(&history).images;
                assert!(kept <= MAX_IMAGES);
                assert!(
                    kept >= turn.min(MAX_IMAGES * 3 / 4),
                    "{kept} in turn {turn}"
                );
                let is_same = previous.iter().zip(&history).all(|(before, after)| {
                    before.content == after.content && before.attachments == after.attachments
                });
                changes += usize::from(!is_same);
                previous = history;
            }
            // 40 images are over the limit, and each step frees five.
            assert_eq!(changes, 8, "{limits:?}");
        }
    }

    #[test]
    fn the_newest_images_are_left_out_only_when_they_have_to() {
        let mut history = [
            user_message("old", &["a.png"]),
            user_message(
                "new",
                &[
                    "b.png", "c.png", "d.png", "e.png", "f.png", "g.png", "h.png", "i.png",
                ],
            ),
        ];
        // One image over the limit. A step is two images, but the second one is new.
        let omitted = omit_oldest_images(&mut history, image_limit(8), 0);
        assert_eq!(omitted.len(), 1);
        assert_eq!(omitted[0].name, "a.png");
    }

    #[test]
    fn oldest_images_are_left_out_first_with_a_note_in_their_place() {
        let mut history = [
            user_message("first", &["a.png", "b.png"]),
            user_message("", &["c.png"]),
            user_message("last", &["d.png"]),
        ];
        let omitted = omit_oldest_images(&mut history, image_limit(2), 0);
        let names: Vec<_> = omitted.iter().map(|image| image.name.as_str()).collect();
        assert_eq!(names, ["a.png", "b.png"]);
        assert_eq!(
            history[0].content,
            "first\n\n[image omitted: a.png]\n\n[image omitted: b.png]"
        );
        assert_eq!(sent_images(&history).images, 2);
        assert_eq!(history[1].content, "");

        // Room for one image and a half.
        let one_image = sent_images(&history[2..]).body_bytes;
        let limits = RequestLimits {
            max_images: None,
            max_body_bytes: Some(one_image * 3 / 2),
        };
        let omitted = omit_oldest_images(&mut history, limits, 0);
        assert_eq!(omitted[0].name, "c.png");
        assert_eq!(history[1].content, "[image omitted: c.png]");
        assert_eq!(history[2].attachments.len(), 1);
    }

    #[test]
    fn images_that_are_never_sent_do_not_count() {
        let mut imported = user_message("", &["name-only.png"]);
        imported.attachments[0].data_base64 = None;
        let mut reply = user_message("", &["reply.png"]);
        reply.role = Role::Assistant;
        let mut history = [imported, reply, user_message("", &["new.png"])];
        assert!(omit_oldest_images(&mut history, image_limit(1), 0).is_empty());
    }

    #[test]
    fn growing_text_pushes_images_out_of_a_request() {
        let limits = RequestLimits {
            max_images: None,
            max_body_bytes: Some(200_000),
        };
        let messages = vec![
            user_message("look", &["old.png"]),
            user_message("", &["new.png"]),
        ];
        assert!(fit_request(&mut request_with(messages.clone()), limits).is_empty());

        // Like the result of a tool in a later round. Quotes take two bytes in JSON.
        let mut grown = messages;
        grown.push(Message::user(
            ConversationId::new(),
            None,
            "\"".repeat(63_000),
        ));
        let mut request = request_with(grown);
        let omitted = fit_request(&mut request, limits);
        assert_eq!(omitted.len(), 1);
        assert_eq!(omitted[0].name, "old.png");
        assert_eq!(sent_images(&request.messages).images, 1);
    }

    #[test]
    fn claude_gets_smaller_images_when_there_are_more_than_twenty() {
        let max_side = |kind: ProviderKind, count| {
            shale_providers::image_limits_for_request(kind, kind.default_base_url(), count)
                .max_dimension
        };
        assert_eq!(max_side(ProviderKind::Anthropic, 20), Some(8_000));
        assert_eq!(max_side(ProviderKind::Anthropic, 21), Some(3_000));
        assert_eq!(max_side(ProviderKind::Google, 21), None);
    }

    /// Pictures stored by older versions or imported can be larger than what is stored today.
    #[test]
    fn claude_on_other_platforms_gets_images_of_at_most_five_megabytes() {
        let max_encoded = |url| {
            let limits = shale_providers::image_limits_for_request(ProviderKind::Anthropic, url, 1);
            limits.max_bytes.div_ceil(3) * 4
        };
        assert_eq!(
            max_encoded(ProviderKind::Anthropic.default_base_url()),
            10_000_000
        );
        assert_eq!(
            max_encoded("https://bedrock-mantle.us-east-1.api.aws/anthropic/v1"),
            5_000_000
        );
    }

    #[test]
    fn notice_names_the_limits_and_some_images() {
        let omitted: Vec<OmittedImage> = (0..7)
            .map(|index| OmittedImage {
                id: AttachmentId::new(),
                name: format!("{index}.png"),
            })
            .collect();
        let limits = shale_core::request_limits(ProviderKind::Google, "", None);
        let notice = left_out_images_notice(&omitted, limits, ProviderKind::Google);
        assert!(
            notice.starts_with("Shale sends at most 3,600 images and 20 MB in one request to"),
            "{notice}"
        );
        assert!(
            notice.contains("`0.png`") && notice.contains("2 more"),
            "{notice}"
        );
        assert!(!notice.contains("`5.png`"), "{notice}");
    }

    #[test]
    fn bmp_and_tiff_become_png_and_keep_their_pixels() {
        for (format, source) in [
            (ForeignFormat::Bmp, ImageFormat::Bmp),
            (ForeignFormat::Tiff, ImageFormat::Tiff),
        ] {
            let bytes = encoded(&gradient(), source);
            assert_eq!(ForeignFormat::from_content(&bytes), Some(format));
            let converted = convert_foreign_image(bytes.clone(), format).expect("converts");
            assert_eq!(converted.size_change, None);
            let png = converted.bytes;
            assert_eq!(sniff_image_mime(&png), Some("image/png"));
            let image = image::load_from_memory(&png).expect("decodable");
            assert_eq!(image.into_rgb8(), gradient().into_rgb8());

            let error = convert_foreign_image(bytes[..bytes.len() / 2].to_vec(), format)
                .expect_err("cut-off file");
            assert!(error.contains(format.name()), "{error}");
            assert!(error.contains("as PNG or JPEG"), "{error}");
        }
    }

    /// A small file can announce any size, and must be refused before memory is reserved.
    #[test]
    fn huge_bmp_and_tiff_are_refused_by_their_header() {
        let mut bmp = encoded(&gradient(), ImageFormat::Bmp);
        bmp[18..22].copy_from_slice(&60_000_i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&60_000_i32.to_le_bytes());
        let error = convert_foreign_image(bmp, ForeignFormat::Bmp).expect_err("too large");
        assert!(error.contains(TOO_MANY_PIXELS), "{error}");

        // 100 megapixels are allowed, but not with 16 bytes for each of them.
        assert!(check_decoded_size(ImageFormat::Tiff, 10_000, 10_000, 1_600_000_000).is_err());
        assert!(check_decoded_size(ImageFormat::Tiff, 10_000, 10_000, 300_000_000).is_ok());
    }

    /// The decoder cannot read these, although the file is fine.
    #[test]
    fn tiff_with_a_palette_says_to_export_the_picture() {
        let gray = DynamicImage::ImageLuma8(image::GrayImage::new(8, 8));
        let mut tiff = encoded(&gray, ImageFormat::Tiff);
        // The tag for the kind of colors: number 262, one 16-bit value.
        let tag = [0x06, 0x01, 3, 0, 1, 0, 0, 0];
        let position = tiff
            .windows(tag.len())
            .position(|window| window == tag)
            .expect("PhotometricInterpretation");
        tiff[position + tag.len()] = 3;

        let error = convert_foreign_image(tiff, ForeignFormat::Tiff).expect_err("palette");
        assert!(error.contains("colors"), "{error}");
        assert!(error.contains("Export it as PNG or JPEG"), "{error}");
    }

    #[test]
    fn color_profile_of_a_tiff_is_kept() {
        let mut profile = vec![0_u8; 132];
        profile[16..20].copy_from_slice(b"RGB ");
        profile[36..40].copy_from_slice(b"acsp");
        let tiff_with = |image: DynamicImage, profile: &[u8]| {
            let mut tiff = Cursor::new(Vec::new());
            let mut encoder = image::codecs::tiff::TiffEncoder::new(&mut tiff);
            encoder
                .set_icc_profile(profile.to_vec())
                .expect("TIFF has profiles");
            image.write_with_encoder(encoder).expect("encode tiff");
            tiff.into_inner()
        };
        let profile_after = |tiff: Vec<u8>| {
            let png = convert_foreign_image(tiff, ForeignFormat::Tiff).expect("converts");
            image::codecs::png::PngDecoder::new(Cursor::new(png.bytes))
                .expect("png")
                .icc_profile()
                .expect("readable profile")
        };

        let kept = profile_after(tiff_with(gradient(), &profile)).expect("profile");
        assert_eq!(Some(&kept), clean_icc_profile(&profile).as_ref());

        // It is also kept when a provider needs the stored picture smaller.
        let stored = convert_foreign_image(tiff_with(gradient(), &profile), ForeignFormat::Tiff)
            .expect("converts");
        let limits = ImageLimits {
            max_dimension: Some(32),
            ..LIMITS
        };
        let mut smaller = attachment("scan.png", "image/png", &stored.bytes);
        let change = fit(&mut smaller, limits).expect("fits").expect("smaller");
        assert_eq!(change.to, (32, 32));
        assert_eq!(smaller.mime_type, "image/jpeg");
        let profile_of_smaller =
            image::codecs::jpeg::JpegDecoder::new(Cursor::new(decoded(&smaller)))
                .expect("jpeg")
                .icc_profile()
                .expect("readable profile");
        assert_eq!(profile_of_smaller, Some(kept));

        // The stored picture has RGB pixels, which a profile for gray does not describe.
        let mut gray_profile = profile.clone();
        gray_profile[16..20].copy_from_slice(b"GRAY");
        let gray = DynamicImage::ImageLuma8(image::GrayImage::new(8, 8));
        assert_eq!(profile_after(tiff_with(gray, &gray_profile)), None);
    }

    #[test]
    fn conversion_is_given_up_and_stopped_after_the_time_limit() {
        let (sender, receiver) = mpsc::channel();
        // Like a decoder that never comes to an end by itself.
        let result: Result<(), String> =
            within_time_limit(Duration::from_millis(20), move |cancel| {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                sender.send(()).expect("the test waits");
                Ok(())
            });
        let error = result.expect_err("took too long");
        assert!(error.contains("took longer than"), "{error}");
        assert!(error.contains(EXPORT_HINT), "{error}");
        receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("the work was told to stop");

        let panicked = within_time_limit::<()>(Duration::from_secs(30), |_| {
            panic!("a decoder that panics on a damaged picture")
        });
        assert!(panicked.expect_err("no result").contains(UNREADABLE));
    }

    #[test]
    fn stuck_system_decoders_block_new_ones_until_they_end() {
        static SLOTS: DecoderSlots = DecoderSlots::new();
        let long = Duration::from_secs(60);
        let first = SLOTS.acquire(long).expect("free slot");
        let _second = SLOTS.acquire(long).expect("free slot");

        // Both have run for longer than this limit, so waiting for them is pointless.
        std::thread::sleep(Duration::from_millis(5));
        assert!(SLOTS.acquire(Duration::from_millis(1)).is_none());

        // A decoder that still has time is waited for.
        let waiting = std::thread::spawn(move || SLOTS.acquire(long).is_some());
        std::thread::sleep(Duration::from_millis(20));
        assert!(!waiting.is_finished());
        drop(first);
        assert!(waiting.join().expect("no panic"));
    }

    #[test]
    fn decoder_cannot_read_on_after_a_stop() {
        let cancel = CancellationToken::new();
        let bytes = [0_u8; 1_000];
        let mut reader = StoppableReader::new(&bytes, &cancel);
        let mut byte = [0_u8; 1];
        for _ in 0..200 {
            reader.read_exact(&mut byte).expect("not stopped");
        }
        cancel.cancel();
        let reads = (0..200)
            .take_while(|_| reader.read_exact(&mut byte).is_ok())
            .count();
        assert!(reads < 64, "{reads}");
    }

    #[test]
    fn notice_about_smaller_images_is_short() {
        let smaller: Vec<SmallerImage> = (0..5)
            .map(|index| SmallerImage {
                id: AttachmentId::new(),
                name: format!("{index}.png"),
                change: SizeChange {
                    from: (5_120, 2_880),
                    to: (2_880, 1_620),
                },
            })
            .collect();
        assert_eq!(
            smaller_images_notice(&smaller[..1]),
            "`0.png`, 5120 x 2880 to 2880 x 1620"
        );
        let notice = smaller_images_notice(&smaller);
        assert!(notice.ends_with("; 2 more"), "{notice}");
    }
}
