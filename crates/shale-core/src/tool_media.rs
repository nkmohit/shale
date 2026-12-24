//! Typed non-text content returned by MCP tools.
//!
//! Tool servers are untrusted, so nothing here relies on the MIME type a server
//! declares. A [`ToolImage`] can only be created from bytes whose real format
//! and dimensions were read from the image header, and consumers that send or
//! decode a stored image call [`ToolImage::verify`] again, because a saved or
//! imported conversation may have been edited outside Shale.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::image::MAX_IMAGE_BYTES;
use crate::mcp::ToolCallRecord;
use crate::mention::{decode_base64, encode_base64};

/// Maximum pixels in one frame of a tool image.
///
/// A few kilobytes of compressed data can declare a canvas of many gigabytes,
/// so the byte limit alone does not bound decoding. 40 megapixels (160 MB
/// decoded) still fits long full-page screenshots.
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;

/// Maximum images kept from one tool call.
pub const MAX_TOOL_IMAGES_PER_CALL: usize = 8;

/// Maximum non-text parts (images, audio, links) kept from one tool call.
pub const MAX_TOOL_OUTPUT_PARTS: usize = 32;

/// Maximum decoded image bytes stored for all tool calls of one message.
///
/// Matches [`MAX_IMAGE_BYTES`], the limit for one attached image. All tool calls
/// of a message share one database row that is rewritten after every call.
pub const MAX_TOOL_IMAGE_BYTES_PER_MESSAGE: u64 = MAX_IMAGE_BYTES as u64;

/// Non-text content of a tool result.
///
/// Text, including a one-line placeholder for every part here, is in
/// [`ToolCallOutput::content`](crate::mcp::ToolCallOutput::content).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolOutputPart {
    Image(ToolImage),
    /// Audio is described but its data is not kept: no provider request or view uses it.
    Audio {
        mime_type: String,
        size_bytes: u64,
    },
    ResourceLink {
        uri: String,
    },
}

/// A verified image returned by a tool.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    /// MIME type detected from the image bytes.
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    /// Decoded size in bytes.
    pub size_bytes: u64,
    /// Canonical base64. Shared because tool records are cloned for every
    /// event, provider round, and rendered frame.
    #[serde(serialize_with = "serialize_shared", deserialize_with = "read_shared")]
    pub data_base64: Arc<str>,
}

fn serialize_shared<S: Serializer>(data: &Arc<str>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(data)
}

fn read_shared<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<str>, D::Error> {
    String::deserialize(deserializer).map(Arc::from)
}

impl fmt::Debug for ToolImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolImage")
            .field("mime_type", &self.mime_type)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("size_bytes", &self.size_bytes)
            .field(
                "data_base64",
                &format_args!("<base64 {} bytes>", self.data_base64.len()),
            )
            .finish()
    }
}

/// Why tool-supplied image data was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ToolImageError {
    #[error("invalid base64 data")]
    InvalidBase64,
    #[error("not a readable PNG, JPEG, WebP, or GIF image")]
    UnsupportedFormat,
    #[error("larger than the {} MiB limit", MAX_IMAGE_BYTES / (1024 * 1024))]
    TooManyBytes,
    #[error("dimensions exceed the {} megapixel limit", MAX_IMAGE_PIXELS / 1_000_000)]
    TooManyPixels,
}

impl ToolImage {
    /// Decodes and checks untrusted base64 image data.
    ///
    /// ASCII whitespace and missing padding are tolerated; the stored data is
    /// re-encoded so providers always receive canonical base64.
    ///
    /// # Errors
    /// Returns [`ToolImageError`] if the data is not a supported image within limits.
    pub fn from_base64(raw: &str) -> Result<Self, ToolImageError> {
        let (bytes, info) = decode_and_inspect(raw)?;
        Ok(Self {
            mime_type: info.mime_type.to_owned(),
            width: info.width,
            height: info.height,
            size_bytes: bytes.len() as u64,
            data_base64: encode_base64(&bytes).into(),
        })
    }

    /// Re-checks a stored image, returning its bytes and properties as read
    /// from those bytes.
    ///
    /// # Errors
    /// Returns [`ToolImageError`] if the data is not a supported image within limits.
    pub fn verify(&self) -> Result<(Vec<u8>, ImageInfo), ToolImageError> {
        decode_and_inspect(&self.data_base64)
    }

    /// One-line description used wherever the image itself is not shown.
    #[must_use]
    pub fn placeholder(&self) -> String {
        format!(
            "[image: {}, {}x{}, {} bytes]",
            self.mime_type, self.width, self.height, self.size_bytes
        )
    }

    /// Rough number of tokens a model spends on this image, for prompt budgets.
    ///
    /// Providers count differently. This is Anthropic's published formula with its
    /// cap, which is on the high side for the others.
    #[must_use]
    pub fn estimated_tokens(&self) -> usize {
        const PIXELS_PER_TOKEN: u64 = 750;
        const MAX_TOKENS: u64 = 1_600;
        let pixels = u64::from(self.width) * u64::from(self.height);
        pixels.div_ceil(PIXELS_PER_TOKEN).clamp(1, MAX_TOKENS) as usize
    }
}

/// Tells the model that `hidden` of the `total` images of a tool result were not
/// sent, so that it does not claim to have seen them.
#[must_use]
pub fn hidden_images_note(hidden: usize, total: usize) -> String {
    format!(
        "[{hidden} of {total} images from this tool call are not visible to you; only the descriptions are available]"
    )
}

fn decode_and_inspect(raw: &str) -> Result<(Vec<u8>, ImageInfo), ToolImageError> {
    // Checked before decoding so an oversized payload is never allocated.
    if raw.len() / 4 * 3 > MAX_IMAGE_BYTES + 3 {
        return Err(ToolImageError::TooManyBytes);
    }
    let bytes = decode_untrusted_base64(raw).ok_or(ToolImageError::InvalidBase64)?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(ToolImageError::TooManyBytes);
    }
    let info = inspect_image(&bytes).ok_or(ToolImageError::UnsupportedFormat)?;
    if u64::from(info.width) * u64::from(info.height) > MAX_IMAGE_PIXELS {
        return Err(ToolImageError::TooManyPixels);
    }
    Ok((bytes, info))
}

/// Decodes base64 from a tool server, tolerating line breaks and missing padding.
#[must_use]
pub fn decode_untrusted_base64(raw: &str) -> Option<Vec<u8>> {
    if raw.len().is_multiple_of(4) && !raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return decode_base64(raw);
    }
    let mut compact: String = raw.split_ascii_whitespace().collect();
    while !compact.len().is_multiple_of(4) {
        compact.push('=');
    }
    decode_base64(&compact)
}

/// Properties read from an image header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub mime_type: &'static str,
    /// Largest width of any frame.
    pub width: u32,
    /// Largest height of any frame.
    pub height: u32,
    pub frame_count: u32,
}

/// Reads the format, dimensions, and frame count of a PNG, JPEG, WebP, or GIF
/// image without decoding pixels. Returns `None` for anything else.
#[must_use]
pub fn inspect_image(bytes: &[u8]) -> Option<ImageInfo> {
    let info = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        inspect_png(bytes)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        inspect_jpeg(bytes)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        inspect_gif(bytes)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        inspect_webp(bytes)
    } else {
        None
    }?;
    (info.width > 0 && info.height > 0 && info.frame_count > 0).then_some(info)
}

fn array_at<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn u16_le(bytes: &[u8], at: usize) -> Option<u32> {
    array_at(bytes, at).map(|b| u32::from(u16::from_le_bytes(b)))
}

fn u16_be(bytes: &[u8], at: usize) -> Option<u32> {
    array_at(bytes, at).map(|b| u32::from(u16::from_be_bytes(b)))
}

fn inspect_png(bytes: &[u8]) -> Option<ImageInfo> {
    if bytes.get(8..16)? != b"\0\0\0\x0dIHDR" {
        return None;
    }
    Some(ImageInfo {
        mime_type: "image/png",
        width: u32::from_be_bytes(array_at(bytes, 16)?),
        height: u32::from_be_bytes(array_at(bytes, 20)?),
        frame_count: 1,
    })
}

fn inspect_jpeg(bytes: &[u8]) -> Option<ImageInfo> {
    let mut width = 0;
    let mut height = 0;
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        let marker = *bytes.get(at + 1)?;
        match marker {
            // Fill byte before a marker.
            0xff => {
                at += 1;
                continue;
            }
            // Standalone markers have no length field.
            0x01 | 0xd0..=0xd8 => {
                at += 2;
                continue;
            }
            // Pixel data starts here, so every frame header has been seen.
            0xda => break,
            0xd9 => return None,
            // SOF0..SOF15, except DHT, JPG, and DAC which share the range.
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                height = height.max(u16_be(bytes, at + 5)?);
                width = width.max(u16_be(bytes, at + 7)?);
            }
            _ => {}
        }
        at += 2 + (u16_be(bytes, at + 2)? as usize).max(2);
    }
    Some(ImageInfo {
        mime_type: "image/jpeg",
        width,
        height,
        frame_count: 1,
    })
}

fn inspect_gif(bytes: &[u8]) -> Option<ImageInfo> {
    /// Byte length of the color table announced by a packed flags byte.
    const fn color_table_len(flags: u8) -> usize {
        if flags & 0x80 == 0 {
            0
        } else {
            3 << ((flags & 0x07) + 1)
        }
    }
    fn skip_sub_blocks(bytes: &[u8], mut at: usize) -> usize {
        while let Some(&len) = bytes.get(at) {
            at += 1 + len as usize;
            if len == 0 {
                break;
            }
        }
        at
    }

    let mut width = u16_le(bytes, 6)?;
    let mut height = u16_le(bytes, 8)?;
    let mut frame_count = 0u32;
    let mut at = 13 + color_table_len(*bytes.get(10)?);
    // A file cut off mid-stream still counts the frames that were present.
    while let Some(&block) = bytes.get(at) {
        match block {
            0x21 => at = skip_sub_blocks(bytes, at + 2),
            0x2c => {
                let (Some(frame_width), Some(frame_height), Some(&flags)) = (
                    u16_le(bytes, at + 5),
                    u16_le(bytes, at + 7),
                    bytes.get(at + 9),
                ) else {
                    break;
                };
                width = width.max(frame_width);
                height = height.max(frame_height);
                frame_count += 1;
                // Descriptor, local color table, LZW code size, then image data.
                at = skip_sub_blocks(bytes, at + 10 + color_table_len(flags) + 1);
            }
            _ => break,
        }
    }
    Some(ImageInfo {
        mime_type: "image/gif",
        width,
        height,
        frame_count,
    })
}

fn inspect_webp(bytes: &[u8]) -> Option<ImageInfo> {
    const FIRST_CHUNK: usize = 12;
    let payload = FIRST_CHUNK + 8;
    let (width, height, frame_count) = match &array_at::<4>(bytes, FIRST_CHUNK)? {
        b"VP8 " => {
            if bytes.get(payload + 3..payload + 6)? != b"\x9d\x01\x2a" {
                return None;
            }
            (
                u16_le(bytes, payload + 6)? & 0x3fff,
                u16_le(bytes, payload + 8)? & 0x3fff,
                1,
            )
        }
        b"VP8L" => {
            if *bytes.get(payload)? != 0x2f {
                return None;
            }
            let bits = u32::from_le_bytes(array_at(bytes, payload + 1)?);
            ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1, 1)
        }
        b"VP8X" => {
            const ANIMATION_FLAG: u8 = 0x02;
            let u24 =
                |at| array_at::<3>(bytes, at).map(|[a, b, c]| u32::from_le_bytes([a, b, c, 0]) + 1);
            let frame_count = if bytes.get(payload)? & ANIMATION_FLAG == 0 {
                1
            } else {
                count_webp_frames(bytes, FIRST_CHUNK)
            };
            (u24(payload + 4)?, u24(payload + 7)?, frame_count)
        }
        _ => return None,
    };
    Some(ImageInfo {
        mime_type: "image/webp",
        width,
        height,
        frame_count,
    })
}

fn count_webp_frames(bytes: &[u8], mut at: usize) -> u32 {
    let mut frames = 0;
    while let (Some(kind), Some(len)) = (array_at::<4>(bytes, at), array_at(bytes, at + 4)) {
        frames += u32::from(&kind == b"ANMF");
        // Chunk payloads are padded to an even length.
        let len = u32::from_le_bytes(len) as usize;
        let Some(next) = len
            .checked_next_multiple_of(2)
            .and_then(|padded| padded.checked_add(at + 8))
        else {
            break;
        };
        at = next;
    }
    frames
}

/// Detects common audio containers from their leading bytes.
#[must_use]
pub fn sniff_audio_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        Some("audio/wav")
    } else if bytes.starts_with(b"OggS") {
        Some("audio/ogg")
    } else if bytes.starts_with(b"fLaC") {
        Some("audio/flac")
    } else if bytes.get(4..8) == Some(b"ftyp") {
        Some("audio/mp4")
    } else if bytes.starts_with(b"\x1a\x45\xdf\xa3") {
        Some("audio/webm")
    } else if bytes.starts_with(b"ID3") {
        Some("audio/mpeg")
    } else {
        // MPEG frame sync; a zero layer field marks AAC in ADTS framing.
        match bytes {
            [0xff, second, ..] if second & 0xf6 == 0xf0 => Some("audio/aac"),
            [0xff, second, ..] if second & 0xe0 == 0xe0 => Some("audio/mpeg"),
            _ => None,
        }
    }
}

/// Drops images from the oldest tool calls until the rest fit in `max_bytes`,
/// and returns the indexes of the calls that changed.
///
/// The newest images are kept because they are what the model and the user are
/// working with. The text placeholders stay, followed by a note.
pub fn trim_tool_images(calls: &mut [ToolCallRecord], max_bytes: u64) -> Vec<usize> {
    let mut kept_bytes = 0u64;
    let mut trimmed = Vec::new();
    for (index, call) in calls.iter_mut().enumerate().rev() {
        let Some(output) = call.output.as_mut() else {
            continue;
        };
        let call_bytes: u64 = output.images().map(|image| image.size_bytes).sum();
        if call_bytes == 0 {
            continue;
        }
        if kept_bytes.saturating_add(call_bytes) <= max_bytes {
            kept_bytes += call_bytes;
            continue;
        }
        output.remove_images();
        output
            .content
            .push_str("\n[images removed: this message reached its image storage limit]");
        trimmed.push(index);
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::ToolCallOutput;
    use serde_json::json;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    fn gif(frames: usize) -> Vec<u8> {
        // 4x3 screen, two-color global table, then an extension block.
        let mut bytes = b"GIF89a\x04\0\x03\0\x80\0\0\0\0\0\xff\xff\xff".to_vec();
        bytes.extend(b"\x21\xf9\x04\0\0\0\0\0");
        for _ in 0..frames {
            bytes.extend(b"\x2c\0\0\0\0\x04\0\x03\0\0\x02\x02\x44\x01\0");
        }
        bytes.push(0x3b);
        bytes
    }

    fn info(mime_type: &'static str, width: u32, height: u32, frame_count: u32) -> ImageInfo {
        ImageInfo {
            mime_type,
            width,
            height,
            frame_count,
        }
    }

    #[test]
    fn reads_dimensions_of_each_supported_format() {
        assert_eq!(
            inspect_image(&png(640, 480)),
            Some(info("image/png", 640, 480, 1))
        );
        assert_eq!(inspect_image(&gif(3)), Some(info("image/gif", 4, 3, 3)));

        let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xc2\0\x0b\x08\0\x20\0\x10\x01\x01\x11\0\xff\xda";
        assert_eq!(inspect_image(jpeg), Some(info("image/jpeg", 16, 32, 1)));

        let lossy = b"RIFF\0\0\0\0WEBPVP8 \x0a\0\0\0\0\0\0\x9d\x01\x2a\x20\0\x10\0";
        assert_eq!(inspect_image(lossy), Some(info("image/webp", 32, 16, 1)));

        // 14-bit fields store size minus one: width 5, height 2.
        let lossless = b"RIFF\0\0\0\0WEBPVP8L\x05\0\0\0\x2f\x04\x40\0\0";
        assert_eq!(inspect_image(lossless), Some(info("image/webp", 5, 2, 1)));

        let animated = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0\x09\0\0\x13\0\0\
            ANMF\x01\0\0\0x\0ANMF\0\0\0\0";
        assert_eq!(inspect_image(animated), Some(info("image/webp", 10, 20, 2)));
    }

    #[test]
    fn truncated_headers_are_rejected_without_panicking() {
        for full in [
            png(1, 1),
            gif(1),
            b"\xff\xd8\xff\xc0\0\x0b\x08\0\x20\0\x10\x01\x01\x11\0\xff\xda".to_vec(),
            b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0\x09\0\0\x13\0\0ANMF\xff\xff\xff\xff"
                .to_vec(),
        ] {
            for end in 0..full.len() {
                let _ = inspect_image(&full[..end]);
            }
        }
        assert_eq!(inspect_image(&png(0, 5)), None);
        assert_eq!(inspect_image(&gif(0)), None);
        assert_eq!(inspect_image(b"<svg xmlns='x'/>"), None);
        assert_eq!(inspect_image(b"%PDF-1.7"), None);
    }

    #[test]
    fn image_type_comes_from_bytes_and_limits_apply() {
        let image = ToolImage::from_base64(&encode_base64(&png(10, 20))).expect("valid png");
        assert_eq!(image.mime_type, "image/png");
        assert_eq!((image.width, image.height), (10, 20));
        assert_eq!(image.placeholder(), "[image: image/png, 10x20, 33 bytes]");

        assert_eq!(
            ToolImage::from_base64("aGVsbG8="),
            Err(ToolImageError::UnsupportedFormat)
        );
        assert_eq!(
            ToolImage::from_base64("not base64!"),
            Err(ToolImageError::InvalidBase64)
        );
        // 33 bytes on the wire, 64 GB decoded.
        assert_eq!(
            ToolImage::from_base64(&encode_base64(&png(131_072, 131_072))),
            Err(ToolImageError::TooManyPixels)
        );
        let mut oversized = png(1, 1);
        oversized.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(
            ToolImage::from_base64(&encode_base64(&oversized)),
            Err(ToolImageError::TooManyBytes)
        );
    }

    #[test]
    fn wrapped_and_unpadded_base64_is_stored_canonically() {
        let mut bytes = png(1, 1);
        bytes.push(0);
        let canonical = encode_base64(&bytes);
        assert!(canonical.ends_with('='));
        let (head, tail) = canonical.trim_end_matches('=').split_at(20);
        let image = ToolImage::from_base64(&format!("{head}\r\n{tail}\n")).expect("valid png");
        assert_eq!(&*image.data_base64, canonical);
    }

    #[test]
    fn verify_ignores_tampered_metadata() {
        let mut image = ToolImage::from_base64(&encode_base64(&png(10, 20))).expect("valid png");
        image.mime_type = "text/html".into();
        image.width = 1;
        let (_, verified) = image.verify().expect("bytes are still valid");
        assert_eq!(verified, info("image/png", 10, 20, 1));
        image.data_base64 = "aGVsbG8=".into();
        assert_eq!(image.verify(), Err(ToolImageError::UnsupportedFormat));
    }

    #[test]
    fn output_round_trips_and_debug_hides_image_data() {
        let image = ToolImage::from_base64(&encode_base64(&png(10, 20))).expect("valid png");
        let data = image.data_base64.clone();
        let output = ToolCallOutput {
            content: image.placeholder(),
            is_error: false,
            structured_content: None,
            parts: vec![
                ToolOutputPart::Image(image),
                ToolOutputPart::Audio {
                    mime_type: "audio/wav".into(),
                    size_bytes: 5,
                },
                ToolOutputPart::ResourceLink {
                    uri: "file:///a".into(),
                },
            ],
        };
        let encoded = serde_json::to_string(&output).expect("serialize");
        assert_eq!(
            serde_json::from_str::<ToolCallOutput>(&encoded).expect("deserialize"),
            output
        );
        assert!(!format!("{output:?}").contains(&*data));

        // Rows written before parts existed still load.
        let legacy: ToolCallOutput =
            serde_json::from_value(json!({"content": "x", "is_error": false})).expect("legacy");
        assert!(legacy.parts.is_empty());
    }

    #[test]
    fn trimming_keeps_the_newest_images() {
        let image = ToolImage::from_base64(&encode_base64(&png(10, 20))).expect("valid png");
        let size = image.size_bytes;
        let mut calls: Vec<ToolCallRecord> = (0..3)
            .map(|i| {
                let mut call = ToolCallRecord::pending("srv", format!("t{i}"), json!({}));
                call.output = Some(ToolCallOutput {
                    content: image.placeholder(),
                    is_error: false,
                    structured_content: None,
                    parts: vec![ToolOutputPart::Image(image.clone())],
                });
                call
            })
            .collect();

        assert_eq!(trim_tool_images(&mut calls, size * 2), vec![0]);
        let counts: Vec<usize> = calls
            .iter()
            .map(|call| call.output.as_ref().map_or(0, |out| out.images().count()))
            .collect();
        assert_eq!(counts, [0, 1, 1]);
        let oldest = &calls[0].output.as_ref().expect("output").content;
        assert!(oldest.starts_with(&image.placeholder()) && oldest.contains("images removed"));
        assert!(trim_tool_images(&mut calls, size * 2).is_empty());
    }

    #[test]
    fn audio_type_comes_from_bytes() {
        assert_eq!(sniff_audio_mime(b"RIFF\0\0\0\0WAVE"), Some("audio/wav"));
        assert_eq!(sniff_audio_mime(b"\xff\xfb\x90\0"), Some("audio/mpeg"));
        assert_eq!(sniff_audio_mime(b"\xff\xf1\x50\0"), Some("audio/aac"));
        assert_eq!(sniff_audio_mime(b"hello"), None);
    }
}
