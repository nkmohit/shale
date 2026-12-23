//! Removes private metadata (EXIF with GPS, XMP, IPTC, comments) from image attachments.
//!
//! Metadata lives in its own segments or chunks, so it is cut out of the container without
//! touching the compressed pixels. Pixels are re-encoded only when EXIF asks for a rotation,
//! because dropping the tag would otherwise leave the picture on its side.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder as _, ImageFormat, ImageResult};
use shale_core::{Attachment, AttachmentKind, Message};

/// Largest decoded pixel buffer accepted, so a small file cannot expand without bound.
const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;

/// Quality for photos whose rotation is baked into the pixels.
const ROTATED_JPEG_QUALITY: u8 = 90;

const EXIF_HEADER: &[u8] = b"Exif\0\0";
const ICC_HEADER: &[u8] = b"ICC_PROFILE\0";
const PNG_SIGNATURE_LEN: usize = 8;
/// `RIFF`, the file size, then `WEBP`.
const WEBP_HEADER_LEN: usize = 12;

/// An image without private metadata.
#[derive(Debug)]
pub(super) struct StrippedImage {
    pub(super) bytes: Vec<u8>,
    /// MIME type of `bytes` when the pixels were re-encoded, which can change the format.
    pub(super) reencoded_mime: Option<&'static str>,
}

/// Returns `bytes` without metadata that is not needed to render the picture.
///
/// Color profiles and animation settings are kept. A damaged image is cleaned as far as its
/// structure can be followed; the unreadable rest is kept, as decoders cannot read it either.
///
/// # Errors
/// Returns the reason when `bytes` is not one of the formats Shale can send. Its metadata
/// cannot be located, so passing it on could leak a location (HEIC renamed to `.jpg`).
pub(super) fn strip_image_metadata(bytes: &[u8]) -> Result<StrippedImage, String> {
    let (format, strip): (ImageFormat, StripContainer) = match image::guess_format(bytes) {
        Ok(format @ ImageFormat::Jpeg) => (format, strip_jpeg),
        Ok(format @ ImageFormat::Png) => (format, strip_png),
        Ok(format @ ImageFormat::WebP) => (format, strip_webp),
        Ok(ImageFormat::Gif) => {
            return Ok(StrippedImage {
                bytes: strip_gif(bytes),
                reencoded_mime: None,
            });
        }
        _ => return Err("file content is not a PNG, JPEG, WebP, or GIF image".into()),
    };

    let stripped = strip(bytes, None);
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
    match bake_orientation(&stripped.bytes, format, orientation) {
        Ok(Some(rotated)) => Ok(rotated),
        // Animated, too large or undecodable: keep an EXIF block with only the rotation.
        not_baked => {
            if let Err(err) = not_baked {
                tracing::debug!(error = %err, "could not rotate image pixels");
            }
            Ok(StrippedImage {
                bytes: strip(bytes, Some(orientation)).bytes,
                reencoded_mime: None,
            })
        }
    }
}

/// Strips image attachments in place. Images that are already clean are left untouched, as
/// is data that is not a supported image, which no provider adapter can decode.
pub(super) fn strip_attachment_metadata(attachments: &mut [Attachment]) {
    for attachment in attachments {
        if attachment.kind != AttachmentKind::Image {
            continue;
        }
        // Malformed base64 is reported by the provider serializer.
        let Some(bytes) = attachment
            .data_base64
            .as_deref()
            .and_then(|data| STANDARD.decode(data.trim()).ok())
            .filter(|bytes| !bytes.is_empty())
        else {
            continue;
        };
        match strip_image_metadata(&bytes) {
            Ok(stripped) if stripped.bytes != bytes => {
                attachment.size_bytes = stripped.bytes.len() as u64;
                attachment.data_base64 = Some(shale_core::encode_base64(&stripped.bytes));
                if let Some(mime_type) = stripped.reencoded_mime {
                    attachment.mime_type = mime_type.to_owned();
                }
            }
            Ok(_) => {}
            Err(reason) => {
                tracing::warn!(attachment_id = %attachment.id, reason, "image metadata not removed");
            }
        }
    }
}

/// Strips every image replayed in `history`. Messages stored by older versions, or imported,
/// still carry the original metadata.
pub(super) fn strip_history_metadata(history: &mut [Message]) {
    for message in history {
        strip_attachment_metadata(&mut message.attachments);
    }
}

/// A rebuilt container, and the raw EXIF (TIFF) block that was found in it.
struct Container {
    bytes: Vec<u8>,
    exif: Option<Vec<u8>>,
}

/// Rebuilds a container without metadata. Given an orientation, the EXIF block is replaced by
/// one that holds only that.
type StripContainer = fn(&[u8], Option<Orientation>) -> Container;

/// Rotates the pixels of an already stripped image. Returns `None` when that would lose an
/// animation or produce a file over the attachment size limit.
fn bake_orientation(
    bytes: &[u8],
    format: ImageFormat,
    orientation: Orientation,
) -> ImageResult<Option<StrippedImage>> {
    let input = Cursor::new(bytes);
    let decoded = match format {
        ImageFormat::Jpeg => decode_bounded(JpegDecoder::new(input)?)?,
        ImageFormat::Png => {
            let decoder = PngDecoder::new(input)?;
            if decoder.is_apng()? {
                return Ok(None);
            }
            decode_bounded(decoder)?
        }
        _ => {
            let decoder = WebPDecoder::new(input)?;
            if decoder.has_animation() {
                return Ok(None);
            }
            decode_bounded(decoder)?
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
    Ok(
        (output.len() <= shale_providers::MAX_IMAGE_BYTES).then_some(StrippedImage {
            bytes: output,
            reencoded_mime: Some(mime_type),
        }),
    )
}

/// Decodes an image and the color profile that describes the decoded pixels, or returns
/// `None` when the pixels would need too much memory.
fn decode_bounded(
    mut decoder: impl ImageDecoder,
) -> ImageResult<Option<(DynamicImage, Option<Vec<u8>>)>> {
    if decoder.total_bytes() > MAX_DECODED_BYTES {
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
fn strip_jpeg(bytes: &[u8], keep_orientation: Option<Orientation>) -> Container {
    let mut out = bytes[..2].to_vec();
    if let Some(orientation) = keep_orientation {
        let tiff = orientation_only_exif(orientation);
        let segment_len = (2 + EXIF_HEADER.len() + tiff.len()) as u16;
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&segment_len.to_be_bytes());
        out.extend_from_slice(EXIF_HEADER);
        out.extend_from_slice(&tiff);
    }
    let mut exif = None;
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
        let mut end = (pos + 2 + length.max(2)).min(bytes.len());
        let payload = bytes.get(pos + 4..end).unwrap_or_default();
        let keep = match marker {
            // JFIF density. The JFXX variant only holds a thumbnail.
            0xE0 => payload.starts_with(b"JFIF\0"),
            0xE1 => {
                if let Some(tiff) = payload.strip_prefix(EXIF_HEADER) {
                    exif.get_or_insert_with(|| tiff.to_vec());
                }
                false
            }
            0xE2 => payload.starts_with(ICC_HEADER),
            // Adobe marker: says how the color channels are encoded.
            0xEE => payload.starts_with(b"Adobe"),
            0xE3..=0xEF | 0xFE => false,
            _ => true,
        };
        if marker == 0xDA {
            end = entropy_coded_end(bytes, end);
        }
        if keep {
            out.extend_from_slice(&bytes[pos..end]);
        }
        pos = end;
    }
    Container { bytes: out, exif }
}

/// Finds the marker that ends the compressed data starting at `pos`. Within that data, 0xFF
/// is only followed by a zero byte, a restart marker or padding.
fn entropy_coded_end(bytes: &[u8], pos: usize) -> usize {
    bytes[pos..]
        .windows(2)
        .position(|pair| pair[0] == 0xFF && !matches!(pair[1], 0x00 | 0xD0..=0xD7 | 0xFF))
        .map_or(bytes.len(), |offset| pos + offset)
}

/// Copies only the PNG chunks that affect rendering. Text, time, EXIF and private chunks go.
fn strip_png(bytes: &[u8], keep_orientation: Option<Orientation>) -> Container {
    let mut out = bytes[..PNG_SIGNATURE_LEN].to_vec();
    let mut exif = None;
    let mut pos = PNG_SIGNATURE_LEN;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let kind = &header[4..8];
        if !kind.iter().all(u8::is_ascii_alphabetic) {
            break;
        }
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        // Length, type, data, checksum.
        let end = pos.saturating_add(length).saturating_add(12);
        let end = end.min(bytes.len());
        match kind {
            b"IHDR" | b"PLTE" | b"IDAT" | b"IEND" | b"tRNS" | b"cHRM" | b"gAMA" | b"iCCP"
            | b"sBIT" | b"sRGB" | b"cICP" | b"mDCV" | b"cLLI" | b"bKGD" | b"hIST" | b"pHYs"
            | b"sPLT" | b"acTL" | b"fcTL" | b"fdAT" => out.extend_from_slice(&bytes[pos..end]),
            b"eXIf" if exif.is_none() => {
                exif = Some(bytes[pos + 8..end.saturating_sub(4).max(pos + 8)].to_vec());
                if let Some(orientation) = keep_orientation {
                    let tiff = orientation_only_exif(orientation);
                    let checked = [b"eXIf".as_slice(), &tiff].concat();
                    out.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
                    out.extend_from_slice(&checked);
                    out.extend_from_slice(&png_crc(&checked).to_be_bytes());
                }
            }
            _ => {}
        }
        pos = end;
        if kind == b"IEND" {
            // Anything after the end marker is not part of the picture.
            return Container { bytes: out, exif };
        }
    }
    out.extend_from_slice(&bytes[pos..]);
    Container { bytes: out, exif }
}

/// CRC-32 as used by PNG chunks. Only ever runs over the few bytes of an orientation block.
fn png_crc(data: &[u8]) -> u32 {
    !data.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// Copies only the WebP chunks that affect rendering, then corrects the header to match.
fn strip_webp(bytes: &[u8], keep_orientation: Option<Orientation>) -> Container {
    const EXIF_FLAG: u8 = 0x08;
    const XMP_FLAG: u8 = 0x04;

    let mut out = bytes[..WEBP_HEADER_LEN].to_vec();
    let mut exif = None;
    let mut pos = WEBP_HEADER_LEN;
    while let Some(header) = bytes.get(pos..pos + 8) {
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let data_end = pos.saturating_add(8).saturating_add(length);
        // Chunks are padded to an even length.
        let end = data_end.saturating_add(length % 2).min(bytes.len());
        match &header[..4] {
            b"VP8X" => {
                let flags_at = out.len() + 8;
                out.extend_from_slice(&bytes[pos..end]);
                if let Some(flags) = out.get_mut(flags_at) {
                    *flags &= !(EXIF_FLAG | XMP_FLAG);
                    if keep_orientation.is_some() {
                        *flags |= EXIF_FLAG;
                    }
                }
            }
            b"VP8 " | b"VP8L" | b"ALPH" | b"ANIM" | b"ANMF" | b"ICCP" => {
                out.extend_from_slice(&bytes[pos..end]);
            }
            b"EXIF" if exif.is_none() => {
                let data = &bytes[pos + 8..data_end.min(bytes.len())];
                // Some writers copy the JPEG segment header into the chunk.
                exif = Some(data.strip_prefix(EXIF_HEADER).unwrap_or(data).to_vec());
                if let Some(orientation) = keep_orientation {
                    let tiff = orientation_only_exif(orientation);
                    out.extend_from_slice(b"EXIF");
                    out.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
                    out.extend_from_slice(&tiff);
                }
            }
            _ => {}
        }
        pos = end;
    }
    // Fewer than eight bytes: too short for a chunk.
    out.extend_from_slice(&bytes[pos..]);
    // Leave the size of an already clean file alone, even if it is wrong.
    if out.len() != bytes.len() {
        let riff_size = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    }
    Container { bytes: out, exif }
}

/// Drops GIF comments and application blocks other than looping and color profiles. GIF has
/// no EXIF block, so there is no orientation to preserve.
fn strip_gif(bytes: &[u8]) -> Vec<u8> {
    /// Size in bytes of the color table described by a packed flags byte.
    fn color_table_len(flags: u8) -> usize {
        if flags & 0x80 == 0 {
            0
        } else {
            3 << ((flags & 0x07) + 1)
        }
    }
    /// Skips length-prefixed blocks up to and including the empty one that ends them.
    fn sub_blocks_end(bytes: &[u8], mut pos: usize) -> usize {
        while let Some(&length) = bytes.get(pos) {
            pos += 1 + usize::from(length);
            if length == 0 {
                break;
            }
        }
        pos.min(bytes.len())
    }

    let Some(&screen_flags) = bytes.get(10) else {
        return bytes.to_vec();
    };
    let mut pos = (13 + color_table_len(screen_flags)).min(bytes.len());
    let mut out = bytes[..pos].to_vec();
    while let Some(&introducer) = bytes.get(pos) {
        let (end, keep) = match introducer {
            // Extension: label, then sub-blocks.
            0x21 => {
                let keep = match bytes.get(pos + 1) {
                    Some(0xFE) => false,
                    Some(0xFF) => bytes.get(pos + 3..pos + 14).is_some_and(|application| {
                        matches!(
                            application,
                            b"NETSCAPE2.0" | b"ANIMEXTS1.0" | b"ICCRGBG1012"
                        )
                    }),
                    _ => true,
                };
                (sub_blocks_end(bytes, pos + 2), keep)
            }
            // Image: descriptor, optional color table, code size, then sub-blocks.
            0x2C => {
                let flags = bytes.get(pos + 9).copied().unwrap_or(0);
                let data = pos + 10 + color_table_len(flags) + 1;
                (sub_blocks_end(bytes, data), true)
            }
            // Trailer: anything after it is not part of the picture.
            0x3B => {
                out.push(introducer);
                return out;
            }
            _ => break,
        };
        if keep {
            out.extend_from_slice(&bytes[pos..end]);
        }
        pos = end;
    }
    out.extend_from_slice(&bytes[pos..]);
    out
}

#[cfg(test)]
mod tests;
