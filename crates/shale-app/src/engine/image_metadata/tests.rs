use image::{Rgb, RgbImage, Rgba, RgbaImage};
use shale_core::{AttachmentId, ConversationId};

use super::*;

/// Stands in for every private value: no output may contain it.
const SECRET: &[u8] = b"GPS-52.5200N-13.4050E";

/// EXIF block with an orientation, a GPS IFD pointer and private trailing data.
fn private_exif(orientation: u8) -> Vec<u8> {
    let mut tiff = b"II\x2A\0\x08\0\0\0\x02\0".to_vec();
    tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, orientation, 0, 0, 0]);
    tiff.extend_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 38, 0, 0, 0]);
    tiff.extend_from_slice(&[0; 4]);
    tiff.extend_from_slice(SECRET);
    tiff
}

/// 48x32 with a red top-left quadrant, so rotations are visible in the pixels.
fn picture() -> RgbImage {
    RgbImage::from_fn(48, 32, |x, y| {
        if x < 24 && y < 16 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    })
}

fn encoded(format: ImageFormat) -> Vec<u8> {
    let mut bytes = Vec::new();
    picture()
        .write_to(&mut Cursor::new(&mut bytes), format)
        .expect("encode");
    bytes
}

fn jpeg_segment(marker: u8, payload: &[&[u8]]) -> Vec<u8> {
    let payload = payload.concat();
    let mut segment = vec![0xFF, marker];
    segment.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
    segment.extend_from_slice(&payload);
    segment
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let checked = [kind.as_slice(), data].concat();
    let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
    chunk.extend_from_slice(&checked);
    chunk.extend_from_slice(&png_crc(&checked).to_be_bytes());
    chunk
}

fn webp_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = kind.to_vec();
    chunk.extend_from_slice(&(data.len() as u32).to_le_bytes());
    chunk.extend_from_slice(data);
    chunk.resize(chunk.len().next_multiple_of(2), 0);
    chunk
}

fn jpeg_with_metadata(orientation: u8) -> Vec<u8> {
    let mut jpeg = encoded(ImageFormat::Jpeg);
    let segments = [
        jpeg_segment(0xE1, &[EXIF_HEADER, &private_exif(orientation)]),
        jpeg_segment(0xE1, &[b"http://ns.adobe.com/xap/1.0/\0", SECRET]),
        jpeg_segment(0xED, &[b"Photoshop 3.0\0", SECRET]),
        jpeg_segment(0xFE, &[SECRET]),
    ];
    jpeg.splice(2..2, segments.concat());
    // A second image after the first, as phones write for previews.
    jpeg.extend(jpeg_segment(0xE1, &[EXIF_HEADER, SECRET]));
    jpeg
}

/// Inserts chunks right after IHDR.
fn png_with_chunks(chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut png = encoded(ImageFormat::Png);
    png.splice(33..33, chunks.concat());
    png
}

fn webp_with_metadata(orientation: u8) -> Vec<u8> {
    let simple = encoded(ImageFormat::WebP);
    // Extended header: EXIF and XMP flags, then width and height minus one.
    let mut webp = simple[..WEBP_HEADER_LEN].to_vec();
    webp.extend(webp_chunk(b"VP8X", &[0x0C, 0, 0, 0, 47, 0, 0, 31, 0, 0]));
    webp.extend_from_slice(&simple[WEBP_HEADER_LEN..]);
    webp.extend(webp_chunk(b"EXIF", &private_exif(orientation)));
    webp.extend(webp_chunk(b"XMP ", SECRET));
    let riff_size = webp.len() as u32 - 8;
    webp[4..8].copy_from_slice(&riff_size.to_le_bytes());
    webp
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_red_quadrant_top_right(bytes: &[u8]) {
    let image = image::load_from_memory(bytes).expect("decodable").to_rgb8();
    assert_eq!(image.dimensions(), (32, 48), "width and height are swapped");
    let red = image.get_pixel(26, 6).0;
    let blue = image.get_pixel(6, 6).0;
    assert!(red[0] > 200 && red[2] < 60, "{red:?}");
    assert!(blue[2] > 200 && blue[0] < 60, "{blue:?}");
}

#[test]
fn upright_images_lose_metadata_but_keep_their_exact_pixels() {
    let png = png_with_chunks(&[
        png_chunk(b"eXIf", &private_exif(1)),
        png_chunk(b"tEXt", SECRET),
        png_chunk(b"iTXt", SECRET),
        png_chunk(b"tIME", &[0; 7]),
    ]);
    for (original, clean) in [
        (jpeg_with_metadata(1), encoded(ImageFormat::Jpeg)),
        (png, encoded(ImageFormat::Png)),
    ] {
        let stripped = strip_image_metadata(&original).expect("supported");
        assert_eq!(stripped.bytes, clean);
        assert_eq!(stripped.reencoded_mime, None);
    }

    let stripped = strip_image_metadata(&webp_with_metadata(1)).expect("supported");
    assert!(!contains(&stripped.bytes, SECRET));
    assert_eq!(stripped.bytes[20] & 0x0C, 0, "metadata flags are cleared");
    let riff_size = u32::from_le_bytes(stripped.bytes[4..8].try_into().expect("size"));
    assert_eq!(riff_size as usize, stripped.bytes.len() - 8);
    let image = image::load_from_memory(&stripped.bytes).expect("decodable");
    assert_eq!(image.to_rgb8(), picture());
}

#[test]
fn orientation_is_applied_to_the_pixels() {
    let png = png_with_chunks(&[png_chunk(b"eXIf", &private_exif(6))]);
    for (original, mime_type) in [
        (jpeg_with_metadata(6), "image/jpeg"),
        (png, "image/png"),
        (webp_with_metadata(6), "image/jpeg"),
    ] {
        let stripped = strip_image_metadata(&original).expect("supported");
        assert_eq!(stripped.reencoded_mime, Some(mime_type));
        assert!(!contains(&stripped.bytes, SECRET));
        assert!(!contains(&stripped.bytes, EXIF_HEADER));
        assert_red_quadrant_top_right(&stripped.bytes);

        let again = strip_image_metadata(&stripped.bytes).expect("supported");
        assert_eq!(again.bytes, stripped.bytes, "no second re-encoding");
        assert_eq!(again.reencoded_mime, None);
    }
}

#[test]
fn transparency_survives_rotation() {
    let mut webp = Vec::new();
    RgbaImage::from_pixel(8, 4, Rgba([10, 20, 30, 128]))
        .write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
        .expect("encode");
    webp.extend(webp_chunk(b"EXIF", &private_exif(8)));

    let stripped = strip_image_metadata(&webp).expect("supported");
    assert_eq!(stripped.reencoded_mime, Some("image/png"));
    let image = image::load_from_memory(&stripped.bytes).expect("decodable");
    assert_eq!((image.width(), image.height()), (4, 8));
    assert_eq!(image.to_rgba8().get_pixel(0, 0).0, [10, 20, 30, 128]);
}

#[test]
fn unrotatable_images_keep_only_the_orientation_tag() {
    // An animated PNG would lose its frames, and the other two have no decodable pixels.
    let apng = png_with_chunks(&[
        png_chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]),
        png_chunk(b"eXIf", &private_exif(6)),
    ]);
    let mut jpeg = vec![0xFF, 0xD8];
    jpeg.extend(jpeg_segment(0xE1, &[EXIF_HEADER, &private_exif(6)]));
    let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
    webp.extend(webp_chunk(b"VP8X", &[0x0C, 0, 0, 0, 47, 0, 0, 31, 0, 0]));
    webp.extend(webp_chunk(b"EXIF", &private_exif(6)));

    let minimal = orientation_only_exif(Orientation::Rotate90);
    assert_eq!(
        Orientation::from_exif_chunk(&minimal),
        Some(Orientation::Rotate90)
    );
    for original in [apng, jpeg, webp] {
        let stripped = strip_image_metadata(&original).expect("supported");
        assert_eq!(stripped.reencoded_mime, None);
        assert!(!contains(&stripped.bytes, SECRET));
        assert!(contains(&stripped.bytes, &minimal));
        let again = strip_image_metadata(&stripped.bytes).expect("supported");
        assert_eq!(again.bytes, stripped.bytes);
    }
}

#[test]
fn rotated_png_fallback_is_still_a_valid_png() {
    let apng = png_with_chunks(&[
        png_chunk(b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0]),
        png_chunk(b"eXIf", &private_exif(6)),
    ]);
    let stripped = strip_image_metadata(&apng).expect("supported");
    let mut decoder = PngDecoder::new(Cursor::new(&stripped.bytes)).expect("valid chunks");
    assert_eq!(
        decoder.orientation().expect("orientation"),
        Orientation::Rotate90
    );
}

#[test]
fn color_profiles_are_kept() {
    let mut profile = vec![0; 128];
    profile[16..20].copy_from_slice(b"RGB ");
    let mut upright = encoded(ImageFormat::Jpeg);
    upright.splice(2..2, jpeg_segment(0xE2, &[ICC_HEADER, &[1, 1], &profile]));
    let stripped = strip_image_metadata(&upright).expect("supported");
    assert_eq!(stripped.bytes, upright);

    let mut rotated = upright;
    rotated.splice(2..2, jpeg_segment(0xE1, &[EXIF_HEADER, &private_exif(3)]));
    let stripped = strip_image_metadata(&rotated).expect("supported");
    assert_eq!(stripped.reencoded_mime, Some("image/jpeg"));
    let mut decoder = JpegDecoder::new(Cursor::new(&stripped.bytes)).expect("jpeg");
    assert_eq!(decoder.icc_profile().expect("icc"), Some(profile));
}

#[test]
fn gif_comments_and_xmp_are_removed_but_looping_is_kept() {
    let start = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xFF\xFF\xFF";
    let looping = b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\0\0\0";
    let frame = b"\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
    let secret_block = [&[SECRET.len() as u8], SECRET, &[0]].concat();
    let comment = [b"\x21\xFE".as_slice(), &secret_block].concat();
    let xmp = [b"\x21\xFF\x0BXMP DataXMP".as_slice(), &secret_block].concat();

    let original = [
        start,
        looping.as_slice(),
        &comment,
        &xmp,
        frame,
        b";",
        SECRET,
    ]
    .concat();
    let clean = [start, looping.as_slice(), frame, b";"].concat();
    assert_eq!(
        strip_image_metadata(&original).expect("supported").bytes,
        clean
    );
}

#[test]
fn damaged_images_never_panic() {
    let gif = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xFF\xFF\xFF\x21\xFE\x02hi\0\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0;";
    let png = png_with_chunks(&[png_chunk(b"eXIf", &private_exif(6))]);
    for original in [
        jpeg_with_metadata(6),
        png,
        webp_with_metadata(6),
        gif.to_vec(),
    ] {
        for length in 0..original.len() {
            let _ = strip_image_metadata(&original[..length]);
            let mut flipped = original.clone();
            flipped[length] ^= 0xFF;
            let _ = strip_image_metadata(&flipped);
        }
    }
}

#[test]
fn unsupported_content_is_refused() {
    let heic = b"\0\0\0\x18ftypheic";
    let err = strip_image_metadata(heic).expect_err("HEIC metadata cannot be removed");
    assert!(err.contains("not a PNG, JPEG, WebP, or GIF"), "{err}");
}

#[test]
fn history_images_are_cleaned_and_other_attachments_are_not_touched() {
    let attachment = |kind, mime_type: &str, bytes: &[u8]| Attachment {
        id: AttachmentId::new(),
        name: "attachment".into(),
        mime_type: mime_type.into(),
        kind,
        size_bytes: bytes.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(bytes)),
    };
    let text_file = attachment(AttachmentKind::File, "text/plain", &jpeg_with_metadata(1));
    let clean = attachment(
        AttachmentKind::Image,
        "image/png",
        &encoded(ImageFormat::Png),
    );
    let mut message = Message::user(ConversationId::new(), None, "look");
    message.attachments = vec![
        attachment(AttachmentKind::Image, "image/webp", &webp_with_metadata(6)),
        text_file.clone(),
        clean.clone(),
    ];
    let mut history = [message];

    strip_history_metadata(&mut history);

    let [photo, untouched_file, untouched_image] = history[0].attachments.as_slice() else {
        panic!("attachments are not dropped");
    };
    let bytes = STANDARD
        .decode(photo.data_base64.as_deref().expect("data"))
        .expect("valid base64");
    assert_red_quadrant_top_right(&bytes);
    assert_eq!(photo.mime_type, "image/jpeg");
    assert_eq!(photo.size_bytes, bytes.len() as u64);
    assert_eq!(*untouched_file, text_file);
    assert_eq!(*untouched_image, clean);
}
