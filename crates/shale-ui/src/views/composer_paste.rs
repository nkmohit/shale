//! Platform-independent decisions for pasting into the composer.
//!
//! gpui backends disagree about what one copy contains. macOS never reports text together with an
//! image, while Windows reports the text *and* a rendered bitmap of the same Excel range or Word
//! selection, and hands over every `CF_DIB` (all that PrintScreen provides) as BMP. Keeping
//! the choice here, free of view state and of the real clipboard, lets it be tested on any host.

use std::io::Cursor;
use std::path::PathBuf;

use gpui_kit::{ClipboardEntry, ClipboardItem, Image, ImageFormat};

/// Largest image that providers accept (matches `shale_providers::MAX_IMAGE_BYTES`).
pub(super) const MAX_IMAGE_PASTE_BYTES: usize = 20 * 1024 * 1024;

/// Largest BMP/TIFF source worth converting. These are usually uncompressed (a 4K screenshot is
/// about 32 MiB), so the provider limit applies to the resulting PNG and not to the source.
const MAX_CONVERTIBLE_SOURCE_BYTES: usize = 256 * 1024 * 1024;

/// The single representation of a clipboard item that a composer paste uses.
#[derive(Debug, PartialEq)]
pub(super) enum PasteContent<'a> {
    /// Copied files, which the engine attaches from disk.
    Files(Vec<PathBuf>),
    Text(String),
    /// One or more non-empty images.
    Images(Vec<&'a Image>),
    /// Nothing usable.
    Nothing,
}

/// Picks one representation of `item`: files, then text, then images.
///
/// Files come first because macOS adds the file names as text. Text beats images because an image
/// next to text is a rendering of that text. Blank text does not hide an image.
pub(super) fn choose_paste_content(item: &ClipboardItem) -> PasteContent<'_> {
    let mut files = Vec::new();
    let mut text = String::new();
    let mut images = Vec::new();
    for entry in item.entries() {
        match entry {
            ClipboardEntry::ExternalPaths(paths) => files.extend(paths.paths().iter().cloned()),
            ClipboardEntry::String(string) => text.push_str(string.text()),
            ClipboardEntry::Image(image) if image.bytes.is_empty() => {}
            ClipboardEntry::Image(image) => images.push(image),
        }
    }

    if !files.is_empty() {
        PasteContent::Files(files)
    } else if !images.is_empty() && text.trim().is_empty() {
        PasteContent::Images(images)
    } else if !text.is_empty() {
        PasteContent::Text(text)
    } else {
        PasteContent::Nothing
    }
}

/// How a clipboard image becomes an attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImagePastePlan {
    /// Providers accept the format, so the bytes are attached unchanged.
    AttachAsIs {
        mime_type: &'static str,
        extension: &'static str,
    },
    /// Providers reject the format, but [`transcode_to_png`] can decode it.
    ConvertToPng(image::ImageFormat),
    TooLarge,
    Unsupported,
}

pub(super) fn plan_image_paste(format: ImageFormat, byte_len: usize) -> ImagePastePlan {
    let as_is = |mime_type, extension| ImagePastePlan::AttachAsIs {
        mime_type,
        extension,
    };
    let (plan, max_bytes) = match format {
        ImageFormat::Png => (as_is("image/png", "png"), MAX_IMAGE_PASTE_BYTES),
        ImageFormat::Jpeg => (as_is("image/jpeg", "jpg"), MAX_IMAGE_PASTE_BYTES),
        ImageFormat::Webp => (as_is("image/webp", "webp"), MAX_IMAGE_PASTE_BYTES),
        ImageFormat::Gif => (as_is("image/gif", "gif"), MAX_IMAGE_PASTE_BYTES),
        ImageFormat::Bmp => (
            ImagePastePlan::ConvertToPng(image::ImageFormat::Bmp),
            MAX_CONVERTIBLE_SOURCE_BYTES,
        ),
        ImageFormat::Tiff => (
            ImagePastePlan::ConvertToPng(image::ImageFormat::Tiff),
            MAX_CONVERTIBLE_SOURCE_BYTES,
        ),
        _ => return ImagePastePlan::Unsupported,
    };
    if byte_len > max_bytes {
        ImagePastePlan::TooLarge
    } else {
        plan
    }
}

/// Decodes `bytes` and re-encodes them as PNG. The decoder's default allocation limit bounds
/// memory for images whose header claims huge dimensions.
///
/// CPU-heavy for screenshots: call it from a background task, never on the UI thread.
pub(super) fn transcode_to_png(
    bytes: &[u8],
    format: image::ImageFormat,
) -> image::ImageResult<Vec<u8>> {
    let decoded = image::load_from_memory_with_format(bytes, format)?;
    let mut png = Vec::new();
    decoded.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> ClipboardEntry {
        ClipboardEntry::from(value.to_owned())
    }

    fn image(format: ImageFormat, bytes: &[u8]) -> ClipboardEntry {
        ClipboardEntry::Image(Image {
            format,
            bytes: bytes.to_vec(),
            id: 1,
        })
    }

    fn files(paths: &[&str]) -> ClipboardEntry {
        ClipboardEntry::ExternalPaths(gpui_kit::ExternalPaths(
            paths.iter().map(PathBuf::from).collect(),
        ))
    }

    fn item(entries: Vec<ClipboardEntry>) -> ClipboardItem {
        ClipboardItem { entries }
    }

    #[test]
    fn text_wins_over_any_image_in_either_order() {
        for format in [ImageFormat::Bmp, ImageFormat::Png, ImageFormat::Ico] {
            for entries in [
                vec![text("a\tb"), image(format, b"x")],
                vec![image(format, b"x"), text("a\tb")],
            ] {
                assert_eq!(
                    choose_paste_content(&item(entries)),
                    PasteContent::Text("a\tb".into()),
                    "{format:?}"
                );
            }
        }
    }

    #[test]
    fn images_are_used_when_text_is_missing_or_blank() {
        for entries in [
            vec![image(ImageFormat::Bmp, b"x")],
            vec![text(""), image(ImageFormat::Bmp, b"x")],
            vec![text(" \n"), image(ImageFormat::Bmp, b"x")],
        ] {
            let clipboard = item(entries);
            let PasteContent::Images(images) = choose_paste_content(&clipboard) else {
                panic!("expected the image to be chosen from {clipboard:?}");
            };
            assert_eq!(images.len(), 1);
        }
    }

    #[test]
    fn files_win_over_their_names_and_previews() {
        let clipboard = item(vec![
            text("photo.png"),
            image(ImageFormat::Bmp, b"x"),
            files(&["photo.png"]),
        ]);
        assert_eq!(
            choose_paste_content(&clipboard),
            PasteContent::Files(vec![PathBuf::from("photo.png")])
        );
    }

    #[test]
    fn blank_text_alone_is_still_text_and_empty_entries_are_nothing() {
        assert_eq!(
            choose_paste_content(&item(vec![text("\n")])),
            PasteContent::Text("\n".into())
        );
        assert_eq!(
            choose_paste_content(&item(vec![text(""), image(ImageFormat::Png, b"")])),
            PasteContent::Nothing
        );
    }

    #[test]
    fn size_limit_depends_on_whether_the_image_is_converted() {
        let uncompressed_4k_screenshot = 3840 * 2160 * 4 + 54;
        assert_eq!(
            plan_image_paste(ImageFormat::Bmp, uncompressed_4k_screenshot),
            ImagePastePlan::ConvertToPng(image::ImageFormat::Bmp)
        );
        assert_eq!(
            plan_image_paste(ImageFormat::Tiff, MAX_CONVERTIBLE_SOURCE_BYTES + 1),
            ImagePastePlan::TooLarge
        );
        assert_eq!(
            plan_image_paste(ImageFormat::Png, uncompressed_4k_screenshot),
            ImagePastePlan::TooLarge
        );
        assert_eq!(
            plan_image_paste(ImageFormat::Svg, 10),
            ImagePastePlan::Unsupported
        );
    }

    /// The layout gpui produces for a PrintScreen `CF_DIB`: a file header, a 40-byte
    /// `BITMAPINFOHEADER` with `BI_BITFIELDS`, three channel masks, then bottom-up BGRX rows.
    #[test]
    fn windows_screenshot_bitmap_converts_to_an_opaque_png() {
        let mut bmp = b"BM".to_vec();
        bmp.extend(74u32.to_le_bytes()); // file size
        bmp.extend([0; 4]);
        bmp.extend(66u32.to_le_bytes()); // pixel offset
        bmp.extend(40u32.to_le_bytes()); // info header size
        bmp.extend(2i32.to_le_bytes()); // width
        bmp.extend(1i32.to_le_bytes()); // height
        bmp.extend(1u16.to_le_bytes()); // planes
        bmp.extend(32u16.to_le_bytes()); // bits per pixel
        bmp.extend(3u32.to_le_bytes()); // BI_BITFIELDS
        bmp.extend(8u32.to_le_bytes()); // pixel data size
        bmp.extend([0; 16]); // resolution and palette
        for mask in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff] {
            bmp.extend(mask.to_le_bytes());
        }
        // Red then blue, with the unused fourth byte left at zero as Windows does.
        bmp.extend([0, 0, 255, 0, 255, 0, 0, 0]);

        let png = transcode_to_png(&bmp, image::ImageFormat::Bmp).expect("valid bitmap");
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("valid PNG")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn malformed_bitmap_is_an_error() {
        assert!(transcode_to_png(b"BM\0\0", image::ImageFormat::Bmp).is_err());
    }
}
