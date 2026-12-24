//! Pure image helpers shared by the attach, paste, and provider layers.

/// Largest image file (20 MiB) Shale accepts from disk, a drop, or the clipboard.
///
/// This bounds memory use on the way in. Providers accept less than this, so the
/// engine shrinks larger images before they are stored or sent.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Detects a supported image type from its leading magic bytes.
///
/// File extensions and declared MIME types are often wrong (CDNs serve WebP under
/// `.jpg` names), and providers reject an image whose declared type does not match
/// its content. Returns `None` for anything that is not PNG, JPEG, GIF, or WebP.
#[must_use]
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_supported_formats_and_rejects_everything_else() {
        let cases: [(&[u8], Option<&str>); 9] = [
            (b"\x89PNG\r\n\x1a\n", Some("image/png")),
            (&[0xFF, 0xD8, 0xFF, 0xE0], Some("image/jpeg")),
            (b"GIF87a", Some("image/gif")),
            (b"GIF89a", Some("image/gif")),
            (b"RIFF\x04\0\0\0WEBPVP8 ", Some("image/webp")),
            // RIFF containers that are not WebP, and truncated headers.
            (b"RIFF\x04\0\0\0WAVEfmt ", None),
            (b"RIFF\x04\0\0\0WE", None),
            (b"\0\0\0\x18ftypheic", None),
            (b"", None),
        ];
        for (bytes, expected) in cases {
            assert_eq!(sniff_image_mime(bytes), expected, "bytes: {bytes:?}");
        }
    }
}
