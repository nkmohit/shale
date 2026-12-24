//! Removes private metadata (EXIF with GPS, XMP, IPTC, comments) from image attachments.
//!
//! Metadata lives in its own segments or chunks, so it is cut out of the container without
//! touching the compressed pixels. Pixels are re-encoded only when EXIF asks for a rotation,
//! because dropping the tag would otherwise leave the picture on its side.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

mod icc;

use std::io::{Cursor, Read as _, Write as _};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use icc::MAX_ICC_BYTES;
pub(super) use icc::clean_icc_profile;
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder as _, ImageFormat, ImageResult, Limits};
use shale_core::{Attachment, AttachmentKind, Message, Role};

use super::images::{
    MAX_DECODED_IMAGE_BYTES, catch_decoder_panic, check_decoded_size, jpeg_has_end_marker,
};

/// Quality for photos whose rotation is baked into the pixels.
const ROTATED_JPEG_QUALITY: u8 = 90;

const EXIF_HEADER: &[u8] = b"Exif\0\0";
const ICC_HEADER: &[u8] = b"ICC_PROFILE\0";
/// Largest part of a color profile that fits in one JPEG segment.
const JPEG_ICC_PART_LEN: usize = 65_519;
const PNG_SIGNATURE_LEN: usize = 8;
/// `RIFF`, the file size, then `WEBP`.
const WEBP_HEADER_LEN: usize = 12;

/// Why an image is left out. Completes the sentence "`photo.jpg` was not sent: ...".
const UNSUPPORTED: &str = "its content is not a PNG, JPEG, WebP, or GIF image";
const DAMAGED: &str = "it is damaged, so private details such as its location could not be removed";

/// An image without private metadata.
#[derive(Debug)]
pub(super) struct StrippedImage {
    pub(super) bytes: Vec<u8>,
    /// MIME type of `bytes` when the pixels were re-encoded, which can change the format.
    pub(super) reencoded_mime: Option<&'static str>,
}

/// Returns `bytes` without metadata that is not needed to render the picture.
///
/// Animation settings are kept, and color profiles without the details that identify a device.
/// Parts of a damaged image that cannot be parsed are dropped.
///
/// # Errors
/// Returns the reason when `bytes` is not one of the formats Shale can send (such as a HEIC
/// renamed to `.jpg`), or is too damaged to find the picture in it. Its metadata cannot be
/// located, so the image must not be sent or stored.
pub(super) fn strip_image_metadata(bytes: &[u8]) -> Result<StrippedImage, String> {
    let (format, strip): (ImageFormat, StripContainer) = match image::guess_format(bytes) {
        Ok(format @ ImageFormat::Jpeg) => (format, strip_jpeg),
        Ok(format @ ImageFormat::Png) => (format, strip_png),
        Ok(format @ ImageFormat::WebP) => (format, strip_webp),
        Ok(ImageFormat::Gif) => {
            return Ok(StrippedImage {
                bytes: strip_gif(bytes)?,
                reencoded_mime: None,
            });
        }
        _ => return Err(UNSUPPORTED.into()),
    };

    let stripped = strip(bytes, None)?;
    let orientation = stripped
        .exif
        .as_deref()
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    if orientation == Orientation::NoTransforms {
        return Ok(StrippedImage {
            bytes: stripped.bytes,
            reencoded_mime: None,
        });
    }
    let baked = catch_decoder_panic(|| bake_orientation(&stripped.bytes, format, orientation));
    match baked.unwrap_or(Ok(None)) {
        // The encoders write color profiles in their own way, so bring them to the same form.
        Ok(Some((rotated, mime_type))) => Ok(StrippedImage {
            bytes: strip_image_metadata(&rotated)?.bytes,
            reencoded_mime: Some(mime_type),
        }),
        // Animated, too large or undecodable: keep an EXIF block with only the rotation.
        not_baked => {
            if let Err(err) = not_baked {
                tracing::debug!(error = %err, "could not rotate image pixels");
            }
            Ok(StrippedImage {
                bytes: strip(bytes, Some(orientation))?.bytes,
                reencoded_mime: None,
            })
        }
    }
}

/// Image data that replaces the original because something was removed from it.
#[derive(Debug)]
pub(super) struct CleanedImage {
    pub(super) data_base64: String,
    pub(super) size_bytes: u64,
    /// New MIME type, when rotating the pixels changed the format. Width and height may have
    /// been swapped too.
    pub(super) reencoded_mime: Option<&'static str>,
}

/// Cleans base64 image data from any source: an attachment, or the result of a tool.
///
/// Returns `None` when the image is already clean and can be used as it is.
///
/// # Errors
/// Returns the reason, for the user to read, when the image cannot be cleaned. It must then
/// be neither sent nor stored.
pub(super) fn clean_base64_image(data_base64: &str) -> Result<Option<CleanedImage>, String> {
    let bytes = STANDARD.decode(data_base64.trim()).map_err(|_| DAMAGED)?;
    let stripped = strip_image_metadata(&bytes)?;
    Ok((stripped.bytes != bytes).then(|| CleanedImage {
        data_base64: shale_core::encode_base64(&stripped.bytes),
        size_bytes: stripped.bytes.len() as u64,
        reencoded_mime: stripped.reencoded_mime,
    }))
}

/// Cleans the image attachments of a message and removes those that cannot be cleaned.
///
/// A note in `content` takes the place of each removed image, so that the user and the model
/// know it is missing. Returns one description per removed image.
pub(super) fn clean_message_images(
    content: &mut String,
    attachments: &mut Vec<Attachment>,
) -> Vec<String> {
    let mut omitted = Vec::new();
    attachments.retain_mut(|attachment| {
        if attachment.kind != AttachmentKind::Image {
            return true;
        }
        // Without data there is nothing to clean, and nothing that could be sent.
        let Some(data) = attachment
            .data_base64
            .as_deref()
            .filter(|data| !data.trim().is_empty())
        else {
            return true;
        };
        match clean_base64_image(data) {
            Ok(None) => true,
            Ok(Some(cleaned)) => {
                attachment.size_bytes = cleaned.size_bytes;
                attachment.data_base64 = Some(cleaned.data_base64);
                if let Some(mime_type) = cleaned.reencoded_mime {
                    attachment.mime_type = mime_type.to_owned();
                }
                true
            }
            Err(reason) => {
                omitted.push(format!("`{}` was not sent: {reason}", attachment.name));
                false
            }
        }
    });
    for note in &omitted {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str(&format!("[Image {note}]"));
    }
    omitted
}

/// Cleans every image replayed in `history`, as [`clean_message_images`] does. Messages stored
/// by older versions, or imported, still carry the original metadata.
///
/// Pictures that a model generated are skipped: they are never sent back.
pub(super) fn clean_history_images(history: &mut [Message]) -> Vec<String> {
    history
        .iter_mut()
        .filter(|message| message.role != Role::Assistant)
        .flat_map(|message| clean_message_images(&mut message.content, &mut message.attachments))
        .collect()
}

/// A rebuilt container, and the raw EXIF (TIFF) block that was found in it.
struct Container {
    bytes: Vec<u8>,
    exif: Option<Vec<u8>>,
}

/// Rebuilds a container without metadata. Given an orientation, the EXIF block is replaced by
/// one that holds only that. Fails when no picture can be found.
type StripContainer = fn(&[u8], Option<Orientation>) -> Result<Container, &'static str>;

/// Rotates the pixels of an already stripped image and returns the encoded result with its MIME
/// type. Returns `None` when that would lose an animation or produce a file over the attachment
/// size limit.
fn bake_orientation(
    bytes: &[u8],
    format: ImageFormat,
    orientation: Orientation,
) -> ImageResult<Option<(Vec<u8>, &'static str)>> {
    // The decoder fills the missing part of a cut-off JPEG with gray, and encoding that would
    // make the file look complete.
    if format == ImageFormat::Jpeg && !jpeg_has_end_marker(bytes) {
        return Ok(None);
    }
    let input = Cursor::new(bytes);
    let decoded = match format {
        ImageFormat::Jpeg => decode_bounded(format, JpegDecoder::new(input)?)?,
        ImageFormat::Png => {
            // Reading the header already unpacks some chunks, before the size check below.
            let mut limits = Limits::no_limits();
            limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
            let decoder = PngDecoder::with_limits(input, limits)?;
            if decoder.is_apng()? {
                return Ok(None);
            }
            decode_bounded(format, decoder)?
        }
        _ => {
            let decoder = WebPDecoder::new(input)?;
            if decoder.has_animation() {
                return Ok(None);
            }
            decode_bounded(format, decoder)?
        }
    };
    let Some((mut image, icc_profile)) = decoded else {
        return Ok(None);
    };
    image.apply_orientation(orientation);

    // WebP can only be written losslessly, which makes photos several times larger.
    let has_transparency =
        image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel.0[3] != u8::MAX);
    let mut output = Vec::new();
    let mime_type = if format == ImageFormat::Png || has_transparency {
        let mut encoder = PngEncoder::new(&mut output);
        if let Some(profile) = icc_profile {
            // An unsupported profile only shifts colors slightly, so it is not worth failing.
            let _ = encoder.set_icc_profile(profile);
        }
        image.write_with_encoder(encoder)?;
        "image/png"
    } else {
        if !matches!(image, DynamicImage::ImageLuma8(_)) {
            image = DynamicImage::ImageRgb8(image.into_rgb8());
        }
        let mut encoder = JpegEncoder::new_with_quality(&mut output, ROTATED_JPEG_QUALITY);
        if let Some(profile) = icc_profile {
            let _ = encoder.set_icc_profile(profile);
        }
        image.write_with_encoder(encoder)?;
        "image/jpeg"
    };
    Ok((output.len() <= shale_providers::MAX_IMAGE_BYTES).then_some((output, mime_type)))
}

/// Decodes an image and the color profile that describes the decoded pixels, or returns
/// `None` when the pixels would need too much memory.
fn decode_bounded(
    format: ImageFormat,
    mut decoder: impl ImageDecoder,
) -> ImageResult<Option<(DynamicImage, Option<Vec<u8>>)>> {
    let (width, height) = decoder.dimensions();
    if check_decoded_size(format, width, height, decoder.total_bytes()).is_err() {
        return Ok(None);
    }
    let icc_profile = decoder.icc_profile()?;
    let image = DynamicImage::from_decoder(decoder)?;
    // CMYK is converted to RGB while decoding, so a CMYK profile no longer applies. The
    // color space signature is at byte 16 of the profile header.
    let color_space: &[u8] = if image.color().has_color() {
        b"RGB "
    } else {
        b"GRAY"
    };
    let icc_profile = icc_profile.filter(|profile| profile.get(16..20) == Some(color_space));
    Ok(Some((image, icc_profile)))
}

/// A big-endian TIFF block whose only entry is the Orientation tag (0x0112, one SHORT).
fn orientation_only_exif(orientation: Orientation) -> Vec<u8> {
    let mut tiff = b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0".to_vec();
    tiff.push(orientation.to_exif());
    tiff.extend_from_slice(&[0; 6]);
    tiff
}

/// Copies the JPEG segments that affect rendering and stops at the end of the first image.
/// Phones append previews, depth maps and videos there, each with metadata of its own.
fn strip_jpeg(
    bytes: &[u8],
    keep_orientation: Option<Orientation>,
) -> Result<Container, &'static str> {
    let mut out = bytes[..2].to_vec();
    if let Some(orientation) = keep_orientation {
        let tiff = orientation_only_exif(orientation);
        push_jpeg_segment(&mut out, 0xE1, &[EXIF_HEADER, &tiff]);
    }
    let mut exif = None;
    let mut icc_parts: Vec<&[u8]> = Vec::new();
    let mut icc_at = out.len();
    let mut pos = 2;
    while pos + 1 < bytes.len() {
        let marker = bytes[pos + 1];
        // Decoders skip stray bytes between segments, and 0xFF may be repeated as padding.
        if bytes[pos] != 0xFF || matches!(marker, 0x00 | 0xFF) {
            pos += 1;
            continue;
        }
        if marker == 0xD9 {
            out.extend_from_slice(&bytes[pos..pos + 2]);
            break;
        }
        if matches!(marker, 0x01 | 0xD0..=0xD8) {
            pos += 2;
            continue;
        }
        let Some(length) = bytes.get(pos + 2..pos + 4) else {
            break;
        };
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        let mut end = pos + 2 + length.max(2);
        // A segment that runs past the end of the file cannot be trusted, nor used.
        let Some(payload) = bytes.get(pos + 4..end) else {
            break;
        };
        match marker {
            // Frame headers, tables and restart intervals.
            0xC0..=0xCF | 0xDB..=0xDF => out.extend_from_slice(&bytes[pos..end]),
            0xDA => {
                end = entropy_coded_end(bytes, end);
                out.extend_from_slice(&bytes[pos..end]);
            }
            // Pixel density only. A thumbnail can follow it, also in the JFXX variant.
            0xE0 if payload.starts_with(b"JFIF\0") && payload.len() >= 14 => {
                push_jpeg_segment(&mut out, marker, &[&payload[..12], &[0, 0]]);
            }
            0xE1 => {
                if let Some(tiff) = payload.strip_prefix(EXIF_HEADER) {
                    exif.get_or_insert_with(|| tiff.to_vec());
                }
            }
            0xE2 => {
                if let Some(part) = payload.strip_prefix(ICC_HEADER) {
                    if icc_parts.is_empty() {
                        icc_at = out.len();
                    }
                    icc_parts.push(part);
                }
            }
            // Adobe marker: says how the color channels are encoded.
            0xEE if payload.starts_with(b"Adobe") && payload.len() >= 12 => {
                push_jpeg_segment(&mut out, marker, &[&payload[..12]]);
            }
            _ => {}
        }
        pos = end;
    }
    if let Some(profile) = join_jpeg_icc(icc_parts).and_then(|icc| clean_icc_profile(&icc)) {
        let parts = profile.chunks(JPEG_ICC_PART_LEN);
        let count = parts.len() as u8;
        let mut segments = Vec::new();
        for (number, part) in (1..=count).zip(parts) {
            push_jpeg_segment(&mut segments, 0xE2, &[ICC_HEADER, &[number, count], part]);
        }
        out.splice(icc_at..icc_at, segments);
    }
    Ok(Container { bytes: out, exif })
}

/// Appends a JPEG segment. The payload must be shorter than 64 KiB.
fn push_jpeg_segment(out: &mut Vec<u8>, marker: u8, payload: &[&[u8]]) {
    let payload = payload.concat();
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(&payload);
}

/// Joins the parts of a color profile, each preceded by its number and the number of parts.
/// Returns `None` when there is no profile or a part is missing.
fn join_jpeg_icc(mut parts: Vec<&[u8]>) -> Option<Vec<u8>> {
    parts.sort_by_key(|part| part.first().copied());
    let count = parts.len();
    let mut profile = Vec::new();
    for (index, part) in parts.into_iter().enumerate() {
        let (header, data) = part.split_at_checked(2)?;
        if usize::from(header[0]) != index + 1 || usize::from(header[1]) != count {
            return None;
        }
        profile.extend_from_slice(data);
    }
    (!profile.is_empty()).then_some(profile)
}

/// Finds the marker that ends the compressed data starting at `pos`. Within that data, 0xFF
/// is only followed by a zero byte, a restart marker or padding.
fn entropy_coded_end(bytes: &[u8], pos: usize) -> usize {
    bytes[pos..]
        .windows(2)
        .position(|pair| pair[0] == 0xFF && !matches!(pair[1], 0x00 | 0xD0..=0xD7 | 0xFF))
        .map_or(bytes.len(), |offset| pos + offset)
}

/// Copies only the PNG chunks that affect rendering. Text, time, EXIF and private chunks go, as
/// does everything after a damaged picture chunk.
fn strip_png(
    bytes: &[u8],
    keep_orientation: Option<Orientation>,
) -> Result<Container, &'static str> {
    let mut out = bytes[..PNG_SIGNATURE_LEN].to_vec();
    let mut exif = None;
    let mut has_header = false;
    let mut has_pixels = false;
    let mut has_profile = false;
    let mut pos = PNG_SIGNATURE_LEN;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let kind = &header[4..8];
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        // Length, type, data, checksum.
        let end = pos.saturating_add(length).saturating_add(12);
        let Some(chunk) = bytes.get(pos..end) else {
            break;
        };
        pos = end;
        let (checked, checksum) = chunk[4..].split_at(4 + length);
        let data = &checked[4..];
        let is_intact = checksum == png_checksum(checked);
        match kind {
            b"IEND" => break,
            // Their size is not fixed. A wrong length could make them cover other chunks.
            b"IHDR" | b"PLTE" | b"IDAT" => {
                if !is_intact {
                    break;
                }
                has_header |= kind == b"IHDR";
                has_pixels |= kind == b"IDAT";
                out.extend_from_slice(chunk);
            }
            b"fdAT" if is_intact => out.extend_from_slice(chunk),
            b"iCCP" if is_intact && !has_profile => {
                if let Some(profile) = clean_png_icc(data) {
                    has_profile = true;
                    push_png_chunk(&mut out, b"iCCP", &profile);
                }
            }
            b"eXIf" if exif.is_none() => {
                exif = Some(data.to_vec());
                if let Some(orientation) = keep_orientation {
                    push_png_chunk(&mut out, b"eXIf", &orientation_only_exif(orientation));
                }
            }
            _ if is_intact && png_setting_len(kind).is_some_and(|max| length <= max) => {
                out.extend_from_slice(chunk);
            }
            _ => {}
        }
    }
    if !(has_header && has_pixels) {
        return Err(DAMAGED);
    }
    // Written even when it was missing or cut off, so that the result is complete.
    push_png_chunk(&mut out, b"IEND", &[]);
    Ok(Container { bytes: out, exif })
}

/// Largest valid size of a PNG chunk that holds a rendering setting, or `None` for a chunk that
/// is not needed. Longer chunks could hide other data.
fn png_setting_len(kind: &[u8]) -> Option<usize> {
    Some(match kind {
        b"sRGB" => 1,
        b"gAMA" | b"sBIT" | b"cICP" => 4,
        b"bKGD" => 6,
        b"acTL" | b"cLLI" => 8,
        b"pHYs" => 9,
        b"mDCV" => 24,
        b"fcTL" => 26,
        b"cHRM" => 32,
        b"tRNS" => 256,
        b"hIST" => 512,
        _ => return None,
    })
}

/// Rebuilds the data of an `iCCP` chunk: a name, a zero byte, the compression method (always
/// zero) and the compressed profile.
fn clean_png_icc(data: &[u8]) -> Option<Vec<u8>> {
    let name_len = data.iter().take(80).position(|byte| *byte == 0)?;
    let compressed = data.get(name_len + 2..)?;
    let mut profile = Vec::new();
    // A few megabytes can unpack to gigabytes, so stop just past the limit.
    ZlibDecoder::new(compressed)
        .take(MAX_ICC_BYTES as u64 + 1)
        .read_to_end(&mut profile)
        .ok()?;
    let mut encoder = ZlibEncoder::new(b"ICC\0\0".to_vec(), Compression::default());
    encoder.write_all(&clean_icc_profile(&profile)?).ok()?;
    encoder.finish().ok()
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let checked = [kind.as_slice(), data].concat();
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&checked);
    out.extend_from_slice(&png_checksum(&checked));
}

/// CRC-32 over the type and data of a PNG chunk.
fn png_checksum(checked: &[u8]) -> [u8; 4] {
    let mut crc = flate2::Crc::new();
    crc.update(checked);
    crc.sum().to_be_bytes()
}

/// Copies only the WebP chunks that affect rendering, then corrects the header to match.
fn strip_webp(
    bytes: &[u8],
    keep_orientation: Option<Orientation>,
) -> Result<Container, &'static str> {
    const ICC_FLAG: u8 = 0x20;
    const EXIF_FLAG: u8 = 0x08;
    const XMP_FLAG: u8 = 0x04;

    let mut out = bytes[..WEBP_HEADER_LEN].to_vec();
    let mut exif = None;
    let mut flags_at = None;
    let mut has_profile = false;
    let mut pos = WEBP_HEADER_LEN;
    while let Some((kind, chunk_data, end)) = webp_chunk_at(bytes, pos) {
        match kind {
            b"VP8X" | b"VP8 " | b"VP8L" | b"ALPH" | b"ANIM" | b"ANMF" => {
                // One that runs past the end of the file could cover other chunks.
                let data = chunk_data.ok_or(DAMAGED)?;
                match kind {
                    b"VP8X" if flags_at.is_none() => {
                        flags_at = Some(out.len() + 8);
                        push_webp_chunk(&mut out, kind, data.get(..10).ok_or(DAMAGED)?);
                    }
                    b"VP8X" => {}
                    b"ANIM" => push_webp_chunk(&mut out, kind, data.get(..6).ok_or(DAMAGED)?),
                    b"ANMF" => push_webp_chunk(&mut out, kind, &strip_webp_frame(data)?),
                    _ => push_webp_chunk(&mut out, kind, data),
                }
            }
            b"ICCP" if !has_profile => {
                if let Some(profile) = chunk_data.and_then(clean_icc_profile) {
                    has_profile = true;
                    push_webp_chunk(&mut out, kind, &profile);
                }
            }
            b"EXIF" if exif.is_none() => {
                let data = chunk_data.unwrap_or(&bytes[pos + 8..]);
                // Some writers copy the JPEG segment header into the chunk.
                exif = Some(data.strip_prefix(EXIF_HEADER).unwrap_or(data).to_vec());
                if let Some(orientation) = keep_orientation {
                    push_webp_chunk(&mut out, kind, &orientation_only_exif(orientation));
                }
            }
            _ => {}
        }
        pos = end;
    }
    if let Some(flags) = flags_at.and_then(|at| out.get_mut(at)) {
        *flags &= !(EXIF_FLAG | XMP_FLAG);
        if keep_orientation.is_some() {
            *flags |= EXIF_FLAG;
        }
        if !has_profile {
            *flags &= !ICC_FLAG;
        }
    }
    // Fewer than eight bytes: too short for a chunk, and for a location.
    out.extend_from_slice(&bytes[pos..]);
    // Leave the size of an already clean file alone, even if it is wrong.
    if out.len() != bytes.len() {
        let riff_size = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    }
    Ok(Container { bytes: out, exif })
}

/// A WebP chunk: its type, its data, and where the next chunk starts. The data is `None` when it
/// runs past the end of the file.
type WebpChunk<'a> = (&'a [u8; 4], Option<&'a [u8]>, usize);

/// Reads the WebP chunk at `pos`.
fn webp_chunk_at(bytes: &[u8], pos: usize) -> Option<WebpChunk<'_>> {
    let header = bytes.get(pos..pos + 8)?;
    let (kind, length) = header.split_first_chunk::<4>()?;
    let length = u32::from_le_bytes(length.try_into().ok()?) as usize;
    let data_end = pos.saturating_add(8).saturating_add(length);
    // Chunks are padded to an even length.
    let end = data_end.saturating_add(length % 2).min(bytes.len());
    Some((kind, bytes.get(pos + 8..data_end), end))
}

/// Copies the position of an animation frame and its picture chunks. A frame is a list of chunks
/// itself, and may hold unknown ones.
fn strip_webp_frame(frame: &[u8]) -> Result<Vec<u8>, &'static str> {
    const FRAME_HEADER_LEN: usize = 16;
    let mut pos = FRAME_HEADER_LEN;
    let mut out = frame.get(..pos).ok_or(DAMAGED)?.to_vec();
    while let Some((kind, data, end)) = webp_chunk_at(frame, pos) {
        if matches!(kind, b"ALPH" | b"VP8 " | b"VP8L") {
            push_webp_chunk(&mut out, kind, data.ok_or(DAMAGED)?);
        }
        pos = end;
    }
    Ok(out)
}

fn push_webp_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(kind);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
}

/// Copies the frames of a GIF with their timing and looping. Comments, text and application
/// blocks go, as does everything after a part that cannot be parsed. GIF has no EXIF block, so
/// there is no orientation to preserve.
fn strip_gif(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    /// Size in bytes of the color table described by a packed flags byte.
    fn color_table_len(flags: u8) -> usize {
        if flags & 0x80 == 0 {
            0
        } else {
            3 << ((flags & 0x07) + 1)
        }
    }
    /// Skips length-prefixed blocks up to and including the empty one that ends them. Returns
    /// `None` when the file ends before that.
    fn sub_blocks_end(bytes: &[u8], mut pos: usize) -> Option<usize> {
        loop {
            let length = usize::from(*bytes.get(pos)?);
            pos += 1 + length;
            if length == 0 {
                return Some(pos);
            }
        }
    }

    let screen_flags = *bytes.get(10).ok_or(DAMAGED)?;
    let mut pos = 13 + color_table_len(screen_flags);
    let mut out = bytes.get(..pos).ok_or(DAMAGED)?.to_vec();
    let mut has_frame = false;
    while let Some(&introducer) = bytes.get(pos) {
        let end = match introducer {
            // A stray end-of-block byte, which some encoders write.
            0x00 => Some(pos + 1),
            // Extension: label, then sub-blocks.
            0x21 => sub_blocks_end(bytes, pos + 2),
            // Image: descriptor, optional color table, code size, then sub-blocks.
            0x2C => bytes
                .get(pos + 9)
                .and_then(|flags| sub_blocks_end(bytes, pos + 11 + color_table_len(*flags))),
            // The trailer, or something unknown.
            _ => None,
        };
        let Some(end) = end else {
            break;
        };
        let block = &bytes[pos..end];
        if introducer == 0x2C {
            has_frame = true;
            out.extend_from_slice(block);
        } else if block.starts_with(&[0x21, 0xF9, 4]) {
            // Frame timing and transparency: one sub-block of four bytes.
            out.extend_from_slice(&block[..7]);
            out.push(0);
        } else if block.starts_with(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01")
            || block.starts_with(b"\x21\xFF\x0BANIMEXTS1.0\x03\x01")
        {
            // Number of loops: one sub-block of three bytes.
            out.extend_from_slice(&block[..18]);
            out.push(0);
        }
        pos = end;
    }
    if !has_frame {
        return Err(DAMAGED);
    }
    out.push(0x3B);
    Ok(out)
}

#[cfg(test)]
mod tests;
