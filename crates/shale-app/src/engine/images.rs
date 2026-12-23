//! Fits image attachments to provider limits by re-encoding or downscaling them.
//!
//! Everything here is CPU bound: call it from `tokio::task::spawn_blocking`.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader};
use shale_core::{Attachment, AttachmentKind, Message, sniff_image_mime};
use shale_providers::ImageLimits;

/// Largest decoded pixel buffer accepted, so a small file cannot expand without bound.
const MAX_DECODED_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// JPEG qualities tried at each size before the image is scaled down further.
const JPEG_QUALITIES: [u8; 2] = [90, 80];

/// Scale applied between attempts while the encoded image is still too large.
const SHRINK_STEP: f64 = 0.75;

/// A re-encoded image and its MIME type.
#[derive(Debug)]
struct ReencodedImage {
    bytes: Vec<u8>,
    mime_type: &'static str,
}

/// Returns `None` when `bytes` already fit `limits`, or a smaller version otherwise.
///
/// Opaque images become JPEG, which usually fits at full resolution. Images with
/// transparency stay PNG. Only the first frame of an animation survives.
///
/// Content that is not a supported image format is an error at any size, because
/// providers reject it.
fn shrink_to_limits(bytes: &[u8], limits: ImageLimits) -> Result<Option<ReencodedImage>, String> {
    let format = sniff_image_mime(bytes)
        .and_then(ImageFormat::from_mime_type)
        .ok_or("its content is not a PNG, JPEG, WebP, or GIF image")?;
    let reader = |format| ImageReader::with_format(Cursor::new(bytes), format);
    let exceeds_dimension = |(width, height): (u32, u32)| {
        limits
            .max_dimension
            .is_some_and(|max| width.max(height) > max)
    };
    // An unreadable header says nothing about the limits, so such images pass through.
    let too_many_pixels = reader(format)
        .into_dimensions()
        .is_ok_and(exceeds_dimension);
    if bytes.len() <= limits.max_bytes && !too_many_pixels {
        return Ok(None);
    }

    let unreadable = |err: image::ImageError| format!("it could not be resized: {err}");
    let mut decoder = reader(format).into_decoder().map_err(unreadable)?;
    if decoder.total_bytes() > MAX_DECODED_IMAGE_BYTES {
        return Err("it has too many pixels to resize".into());
    }
    // Re-encoding drops EXIF metadata, so bake the camera rotation into the pixels.
    let orientation = decoder.orientation().map_err(unreadable)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(unreadable)?;
    image.apply_orientation(orientation);

    let has_transparency =
        image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel.0[3] != u8::MAX);
    let image = if has_transparency {
        DynamicImage::ImageRgba8(image.into_rgba8())
    } else {
        DynamicImage::ImageRgb8(image.into_rgb8())
    };

    let longest_side = image.width().max(image.height());
    let mut target_side = longest_side.min(limits.max_dimension.unwrap_or(u32::MAX));
    while target_side > 0 {
        let resized;
        let candidate = if target_side < longest_side {
            resized = image.resize(target_side, target_side, FilterType::Triangle);
            &resized
        } else {
            &image
        };
        if has_transparency {
            let mut png = Vec::new();
            candidate
                .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
                .map_err(unreadable)?;
            if png.len() <= limits.max_bytes {
                return Ok(Some(ReencodedImage {
                    bytes: png,
                    mime_type: "image/png",
                }));
            }
        } else {
            for quality in JPEG_QUALITIES {
                let mut jpeg = Vec::new();
                candidate
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, quality))
                    .map_err(unreadable)?;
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

/// Fits an image attachment to `limits` and corrects its MIME type and size to match
/// the actual bytes. Attachments without inline image data are left alone.
///
/// # Errors
/// Returns the reason when the content is not a supported image format, or when the
/// image is over a limit and cannot be shrunk. The attachment is unchanged then.
pub(super) fn fit_image_attachment(
    attachment: &mut Attachment,
    limits: ImageLimits,
) -> Result<(), String> {
    if attachment.kind != AttachmentKind::Image {
        return Ok(());
    }
    let Some(data) = attachment.data_base64.as_deref().map(str::trim) else {
        return Ok(());
    };
    // Malformed base64 is reported by the provider serializer.
    let Ok(bytes) = STANDARD.decode(data) else {
        return Ok(());
    };
    if bytes.is_empty() {
        return Ok(());
    }
    if let Some(smaller) = shrink_to_limits(&bytes, limits)? {
        attachment.size_bytes = smaller.bytes.len() as u64;
        attachment.mime_type = smaller.mime_type.to_owned();
        attachment.data_base64 = Some(shale_core::encode_base64(&smaller.bytes));
    } else {
        attachment.size_bytes = bytes.len() as u64;
        if let Some(mime_type) = sniff_image_mime(&bytes) {
            attachment.mime_type = mime_type.to_owned();
        }
    }
    Ok(())
}

/// Fits attachments of a new message before it is stored, so that later turns do not
/// have to shrink them again. An image that cannot be fitted is kept as it is, and
/// [`fit_history_images`] reports it when the request is built.
pub(super) fn fit_new_attachments(attachments: &mut [Attachment]) {
    for attachment in attachments {
        if let Err(reason) =
            fit_image_attachment(attachment, shale_providers::PORTABLE_IMAGE_LIMITS)
        {
            tracing::warn!(attachment_id = %attachment.id, reason, "could not fit new image");
        }
    }
}

/// Fits every image replayed in `history` to the limits of the active provider.
///
/// An image that cannot be fitted is replaced by a note in its message. Sending it
/// would fail this turn and every later turn of the conversation. Returns one
/// description per omitted image.
pub(super) fn fit_history_images(history: &mut [Message], limits: ImageLimits) -> Vec<String> {
    let mut omitted = Vec::new();
    for message in history {
        let mut notes = Vec::new();
        message.attachments.retain_mut(|attachment| {
            match fit_image_attachment(attachment, limits) {
                Ok(()) => true,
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

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};
    use shale_core::{AttachmentId, ConversationId};

    use super::*;

    const LIMITS: ImageLimits = ImageLimits {
        max_bytes: 40_000,
        max_dimension: Some(400),
    };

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
            fit_image_attachment(&mut att, LIMITS).expect("fits");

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
        fit_image_attachment(&mut att, LIMITS).expect("fits");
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

        let fitted = shrink_to_limits(&jpeg, LIMITS)
            .expect("resizable")
            .expect("over the dimension limit");
        let image = image::load_from_memory(&fitted.bytes).expect("decodable");
        assert_eq!((image.width(), image.height()), (80, 400));
    }

    #[test]
    fn images_within_limits_keep_their_bytes_but_get_the_real_mime_type() {
        let png = noise_png(20, 20, 255);
        let mut att = attachment("photo.jpg", "image/jpeg", &png);
        fit_image_attachment(&mut att, LIMITS).expect("fits");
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

        let omitted = fit_history_images(&mut history, LIMITS);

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

        let omitted = fit_history_images(&mut history, LIMITS);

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
}
