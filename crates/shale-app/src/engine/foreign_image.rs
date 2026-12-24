//! Recognizes picture formats that no provider reads, which are converted when attached.

use shale_core::MAX_IMAGE_BYTES;

/// Largest BMP or TIFF file that is read. These are mostly uncompressed (a 4K screenshot is
/// about 32 MiB), so the limit for other images would refuse ordinary ones.
const MAX_UNCOMPRESSED_FILE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForeignFormat {
    Bmp,
    Tiff,
    Heic,
    Avif,
}

impl ForeignFormat {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Bmp => "BMP",
            Self::Tiff => "TIFF",
            Self::Heic => "HEIC",
            Self::Avif => "AVIF",
        }
    }

    pub(super) fn from_extension(extension: &str) -> Option<Self> {
        match extension {
            "bmp" | "dib" => Some(Self::Bmp),
            "tif" | "tiff" => Some(Self::Tiff),
            "heic" | "heif" | "hif" => Some(Self::Heic),
            "avif" => Some(Self::Avif),
            _ => None,
        }
    }

    /// Detects the format from the first bytes, because file extensions are often wrong.
    pub(super) fn from_content(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"BM") {
            // Two letters are weak evidence, so the size of the second header must be one
            // that exists.
            let header_size = bytes.get(14..18)?.first_chunk::<4>()?;
            return matches!(
                u32::from_le_bytes(*header_size),
                12 | 16 | 40 | 52 | 56 | 64 | 108 | 124
            )
            .then_some(Self::Bmp);
        }
        // Little and big endian, each as classic TIFF and as BigTIFF.
        if [b"II*\0", b"MM\0*", b"II+\0", b"MM\0+"]
            .iter()
            .any(|magic| bytes.starts_with(*magic))
        {
            return Some(Self::Tiff);
        }
        Self::from_heif_brands(bytes)
    }

    /// HEIC and AVIF share a container, which starts with a list of the brands it follows.
    fn from_heif_brands(bytes: &[u8]) -> Option<Self> {
        if bytes.get(4..8)? != b"ftyp" {
            return None;
        }
        let box_size = u32::from_be_bytes(*bytes.first_chunk::<4>()?);
        let box_end = usize::try_from(box_size).ok()?.min(bytes.len());
        let major = bytes.get(8..12)?;
        // Four bytes after the major brand hold its version.
        let (compatible, _) = bytes.get(16..box_end).unwrap_or_default().as_chunks::<4>();
        let has_brand = |wanted: &[&[u8; 4]]| {
            std::iter::once(major)
                .chain(compatible.iter().map(|brand| brand.as_slice()))
                .any(|brand| wanted.iter().any(|name| brand == name.as_slice()))
        };
        if has_brand(&[b"avif", b"avis"]) {
            Some(Self::Avif)
        } else if has_brand(&[
            b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"mif1", b"msf1",
        ]) {
            Some(Self::Heic)
        } else {
            None
        }
    }
}

/// Largest file with `extension` that is read as an image.
pub(super) fn max_image_file_bytes(extension: &str) -> usize {
    match ForeignFormat::from_extension(extension) {
        Some(ForeignFormat::Bmp | ForeignFormat::Tiff) => MAX_UNCOMPRESSED_FILE_BYTES,
        _ => MAX_IMAGE_BYTES,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_detected_from_content() {
        let mut bmp = b"BM".to_vec();
        bmp.resize(14, 0);
        bmp.extend(40_u32.to_le_bytes());
        let cases: [(&[u8], Option<ForeignFormat>); 11] = [
            (&bmp, Some(ForeignFormat::Bmp)),
            (b"BMW is a car maker, not a bitmap", None),
            (b"BM", None),
            (b"II*\0\x08\0\0\0", Some(ForeignFormat::Tiff)),
            (b"MM\0*\0\0\0\x08", Some(ForeignFormat::Tiff)),
            (
                b"\0\0\0\x18ftypheic\0\0\0\0mif1heic",
                Some(ForeignFormat::Heic),
            ),
            // A cut-off header still names its format.
            (b"\0\0\0\x18ftypheic", Some(ForeignFormat::Heic)),
            // Some encoders name only the container first.
            (
                b"\0\0\0\x18ftypmif1\0\0\0\0mif1avif",
                Some(ForeignFormat::Avif),
            ),
            (b"\0\0\0\x18ftypisom\0\0\0\0isommp42", None),
            (b"\x89PNG\r\n\x1a\n", None),
            (b"", None),
        ];
        for (bytes, expected) in cases {
            assert_eq!(ForeignFormat::from_content(bytes), expected, "{bytes:?}");
        }
    }
}
