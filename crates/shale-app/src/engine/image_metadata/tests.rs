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
    let mut chunk = Vec::new();
    push_png_chunk(&mut chunk, kind, data);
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

/// A display profile as macOS writes it: device details in the header, in the texts and in the
/// private `mmod` tag. `mmod_len` sets how much data that tag has.
fn display_profile(version: u8, mmod_len: usize) -> Vec<u8> {
    let xyz = |x: u32| [b"XYZ \0\0\0\0".as_slice(), &x.to_be_bytes(), &[0; 8]].concat();
    let mut mmod = [b"mmod\0\0\0\0", SECRET].concat();
    mmod.resize(mmod_len.max(mmod.len()), 0);
    // A curve with one value, followed by bytes that do not belong to it.
    let curve = [b"curv\0\0\0\0\0\0\0\x01\x02\x33".as_slice(), SECRET].concat();
    let data = [
        (vec![*b"desc"], [b"desc\0\0\0\0", SECRET].concat()),
        (vec![*b"cprt"], [b"text\0\0\0\0", SECRET].concat()),
        (vec![*b"dscm"], [b"mluc\0\0\0\0", SECRET].concat()),
        (vec![*b"mmod"], mmod),
        (vec![*b"wtpt"], xyz(1)),
        (vec![*b"rXYZ"], xyz(2)),
        (vec![*b"gXYZ"], xyz(3)),
        (vec![*b"bXYZ"], xyz(4)),
        (vec![*b"rTRC", *b"gTRC", *b"bTRC"], curve),
    ];
    let tag_count: usize = data.iter().map(|(names, _)| names.len()).sum();
    let mut table = (tag_count as u32).to_be_bytes().to_vec();
    let mut body = Vec::new();
    for (names, tag) in data {
        for name in names {
            table.extend_from_slice(&name);
            table.extend_from_slice(&((132 + 12 * tag_count + body.len()) as u32).to_be_bytes());
            table.extend_from_slice(&(tag.len() as u32).to_be_bytes());
        }
        body.extend(tag);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    let mut header = vec![0; 128];
    header[..4].copy_from_slice(&((128 + table.len() + body.len()) as u32).to_be_bytes());
    header[8] = version;
    header[12..24].copy_from_slice(b"mntrRGB XYZ ");
    header[36..40].copy_from_slice(b"acsp");
    // Device maker, model and serial number, then the profile checksum.
    header[48..64].copy_from_slice(&SECRET[..16]);
    header[84..100].copy_from_slice(&SECRET[..16]);
    [header, table, body].concat()
}

fn icc_tag<'a>(profile: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    let number = |at: usize| u32::from_be_bytes(profile[at..at + 4].try_into().unwrap()) as usize;
    (0..number(128))
        .map(|index| 132 + 12 * index)
        .find(|at| profile[*at..at + 4] == name[..])
        .map(|at| &profile[number(at + 4)..number(at + 4) + number(at + 8)])
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("compress");
    encoder.finish().expect("compress")
}

fn png_icc_chunk(profile: &[u8]) -> Vec<u8> {
    png_chunk(b"iCCP", &[SECRET, &[0, 0], &zlib(profile)].concat())
}

fn icc_profile_of(bytes: &[u8]) -> Option<Vec<u8>> {
    let input = Cursor::new(bytes);
    match image::guess_format(bytes).expect("known format") {
        ImageFormat::Jpeg => JpegDecoder::new(input).expect("jpeg").icc_profile(),
        ImageFormat::Png => PngDecoder::new(input).expect("png").icc_profile(),
        _ => WebPDecoder::new(input).expect("webp").icc_profile(),
    }
    .expect("readable profile")
}

#[test]
fn color_profiles_keep_their_colors_but_not_the_device() {
    for version in [2, 4] {
        // Larger than one JPEG segment, so that the profile is split.
        let profile = display_profile(version, 100_000);
        let clean = clean_icc_profile(&profile).expect("valid profile");
        assert!(!contains(&clean, &SECRET[..8]));
        assert_eq!(clean[..4], (clean.len() as u32).to_be_bytes());
        assert_eq!(
            clean[12..24],
            profile[12..24],
            "device class and color spaces"
        );
        assert_eq!(icc_tag(&clean, b"mmod"), None);
        for name in [b"wtpt", b"rXYZ", b"gXYZ", b"bXYZ"] {
            assert_eq!(icc_tag(&clean, name), icc_tag(&profile, name));
        }
        for name in [b"rTRC", b"gTRC", b"bTRC"] {
            let curve = icc_tag(&profile, name).expect("curve");
            assert_eq!(icc_tag(&clean, name), Some(&curve[..14]));
        }
        assert_eq!(clean_icc_profile(&clean), Some(clean.clone()));

        for orientation in [1, 3] {
            let mut jpeg = jpeg_with_metadata(orientation);
            let (first, second) = profile.split_at(60_000);
            let parts = [
                jpeg_segment(0xE2, &[ICC_HEADER, &[1, 2], first]),
                jpeg_segment(0xE2, &[ICC_HEADER, &[2, 2], second]),
            ];
            jpeg.splice(2..2, parts.concat());
            let png = png_with_chunks(&[
                png_icc_chunk(&profile),
                png_chunk(b"eXIf", &private_exif(orientation)),
            ]);
            let mut webp = webp_with_metadata(orientation);
            webp[20] |= 0x20;
            webp.splice(30..30, webp_chunk(b"ICCP", &profile));

            for original in [jpeg, png, webp] {
                let stripped = strip_image_metadata(&original).expect("supported");
                assert_eq!(stripped.reencoded_mime.is_some(), orientation == 3);
                assert!(!contains(&stripped.bytes, &SECRET[..8]));
                assert_eq!(icc_profile_of(&stripped.bytes), Some(clean.clone()));
                let again = strip_image_metadata(&stripped.bytes).expect("supported");
                assert_eq!(again.bytes, stripped.bytes);
            }
        }
    }
}

#[test]
fn unusable_color_profiles_are_dropped() {
    let profile = display_profile(2, 0);
    // Tags that each claim most of the profile, starting at the same valid value.
    let mut overlapping = profile.clone();
    let white_point = 132 + 12 * 4;
    for index in 0..4 {
        let at = white_point + 12 * index;
        overlapping.copy_within(white_point + 4..white_point + 8, at + 4);
        overlapping[at + 8..at + 12].copy_from_slice(&(300 + index as u32).to_be_bytes());
    }
    // Compresses to a few kilobytes.
    let oversized = display_profile(2, MAX_ICC_BYTES * 4);
    for unusable in [&profile[..100], SECRET, &overlapping, &oversized] {
        assert_eq!(clean_icc_profile(unusable), None);
        let png = png_with_chunks(&[
            png_icc_chunk(unusable),
            png_chunk(b"eXIf", &private_exif(6)),
        ]);
        let stripped = strip_image_metadata(&png).expect("supported");
        assert_eq!(icc_profile_of(&stripped.bytes), None);
        assert_red_quadrant_top_right(&stripped.bytes);
    }

    let mut webp = webp_with_metadata(1);
    webp[20] |= 0x20;
    webp.splice(30..30, webp_chunk(b"ICCP", SECRET));
    let stripped = strip_image_metadata(&webp).expect("supported");
    assert_eq!(stripped.bytes[20] & 0x20, 0, "the profile flag is cleared");
    assert!(!contains(&stripped.bytes, SECRET));

    // The second half is missing.
    let mut jpeg = encoded(ImageFormat::Jpeg);
    jpeg.splice(2..2, jpeg_segment(0xE2, &[ICC_HEADER, &[1, 2], &profile]));
    let stripped = strip_image_metadata(&jpeg).expect("supported");
    assert_eq!(stripped.bytes, encoded(ImageFormat::Jpeg));
}

#[test]
fn jpeg_thumbnails_and_surplus_bytes_are_removed() {
    let clean = encoded(ImageFormat::Jpeg);
    assert_eq!(
        clean[2..4],
        [0xFF, 0xE0],
        "the encoder writes a JFIF segment"
    );
    let density = &clean[6..18];
    let mut original = b"\xFF\xD8".to_vec();
    // A thumbnail of 7x1 pixels, three bytes each.
    original.extend(jpeg_segment(0xE0, &[density, &[7, 1], SECRET]));
    original.extend(jpeg_segment(0xE0, &[b"JFXX\0\x10", SECRET]));
    // Unassigned markers, which decoders skip.
    original.extend(jpeg_segment(0xF0, &[SECRET]));
    original.extend(jpeg_segment(0x02, &[SECRET]));
    original.extend_from_slice(&clean[20..]);

    let stripped = strip_image_metadata(&original).expect("supported");
    assert_eq!(stripped.bytes, clean);
}

#[test]
fn png_metadata_is_removed_wherever_it_hides() {
    let clean = encoded(ImageFormat::Png);
    let mut damaged_name = png_chunk(b"abCd", b"");
    damaged_name[4] = 0;
    let mut wrong_length = png_chunk(b"abCd", b"");
    wrong_length[0] = 0x7F;
    let mut bad_checksum = png_chunk(b"gAMA", &SECRET[..4]);
    bad_checksum[12] ^= 1;
    let secret_exif = png_chunk(b"eXIf", &private_exif(1));

    // Next to the header, with intact chunks after it.
    let hidden = [
        damaged_name.clone(),
        secret_exif.clone(),
        bad_checksum,
        png_chunk(b"zTXt", SECRET),
        png_chunk(b"prVt", SECRET),
        png_chunk(b"sPLT", SECRET),
        // Longer than this chunk can be.
        png_chunk(b"pHYs", SECRET),
    ];
    let stripped = strip_image_metadata(&png_with_chunks(&hidden)).expect("supported");
    assert_eq!(stripped.bytes, clean);

    // After the pixels, where nothing can be parsed any more.
    let mut original = clean[..clean.len() - 12].to_vec();
    original.extend(wrong_length.clone());
    original.extend(secret_exif.clone());
    original.extend_from_slice(&clean[clean.len() - 12..]);
    original.extend_from_slice(SECRET);
    let stripped = strip_image_metadata(&original).expect("supported");
    assert_eq!(stripped.bytes, clean);

    // Before the pixels: they cannot be found, so the image is refused.
    let refused = strip_image_metadata(&png_with_chunks(&[wrong_length, secret_exif]));
    assert_eq!(refused.expect_err("no pixels"), DAMAGED);
}

#[test]
fn picture_chunks_that_cover_metadata_are_not_copied() {
    // A wrong length makes the pixel data include the EXIF chunk behind it.
    let mut png = encoded(ImageFormat::Png);
    let end = png.len() - 12;
    let secret_exif = png_chunk(b"eXIf", &private_exif(1));
    png.splice(end..end, secret_exif.clone());
    let pixels = png.windows(4).position(|w| w == b"IDAT").expect("IDAT") - 4;
    let length = (end + secret_exif.len() - pixels - 12) as u32;
    png[pixels..pixels + 4].copy_from_slice(&length.to_be_bytes());
    assert_eq!(strip_image_metadata(&png).expect_err("checksum"), DAMAGED);

    let mut webp = webp_with_metadata(1);
    let pixels = webp.windows(4).position(|w| w == b"VP8L").expect("VP8L");
    webp[pixels + 6] = 0xFF;
    assert_eq!(strip_image_metadata(&webp).expect_err("too long"), DAMAGED);

    let mut jpeg = b"\xFF\xD8\xFF\xDB\xFF\xFF".to_vec();
    jpeg.extend(jpeg_segment(0xE1, &[EXIF_HEADER, &private_exif(1)]));
    let stripped = strip_image_metadata(&jpeg).expect("supported");
    assert!(!contains(&stripped.bytes, SECRET));
}

#[test]
fn metadata_inside_webp_animation_frames_is_removed() {
    let simple = encoded(ImageFormat::WebP);
    let pixels = &simple[WEBP_HEADER_LEN..];
    let animation = |frame_extra: &[u8], settings_extra: &[u8]| {
        // Position, width and height minus one, duration and flags.
        let position = [0, 0, 0, 0, 0, 0, 47, 0, 0, 31, 0, 0, 100, 0, 0, 0];
        let frame = [&position, pixels, frame_extra].concat();
        let mut webp = simple[..WEBP_HEADER_LEN].to_vec();
        let size = [0x02, 0, 0, 0, 47, 0, 0, 31, 0, 0];
        webp.extend(webp_chunk(b"VP8X", &[&size, settings_extra].concat()));
        webp.extend(webp_chunk(b"ANIM", &[&[0; 6], settings_extra].concat()));
        webp.extend(webp_chunk(b"ANMF", &frame));
        let riff_size = webp.len() as u32 - 8;
        webp[4..8].copy_from_slice(&riff_size.to_le_bytes());
        webp
    };
    let secret_chunk = webp_chunk(b"EXIF", &private_exif(1));
    let stripped = strip_image_metadata(&animation(&secret_chunk, SECRET)).expect("supported");
    let clean = animation(&[], &[]);
    assert_eq!(stripped.bytes, clean);
    let image = image::load_from_memory(&clean).expect("decodable");
    assert_eq!(image.to_rgb8(), picture());
}

#[test]
fn gif_comments_and_xmp_are_removed_but_looping_is_kept() {
    let start: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xFF\xFF\xFF";
    let looping = b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\0\0\0";
    let frame = b"\x2C\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0";
    let secret_block = [&[SECRET.len() as u8], SECRET, &[0]].concat();
    let comment = [b"\x21\xFE".as_slice(), &secret_block].concat();
    let xmp = [b"\x21\xFF\x0BXMP DataXMP".as_slice(), &secret_block].concat();

    let surplus = [&looping[..18], &[SECRET.len() as u8], SECRET, &[0]].concat();
    let timing = b"\x21\xF9\x04\0\x0A\0\0\0";
    let timing_surplus = [&timing[..7], &[SECRET.len() as u8], SECRET, &[0]].concat();
    let icc = [b"\x21\xFF\x0BICCRGBG1012".as_slice(), &secret_block].concat();
    let text = [b"\x21\x01".as_slice(), &secret_block].concat();

    let original = [
        start,
        &surplus,
        &comment,
        // A stray zero byte, which does not stop decoders.
        &[0],
        &xmp,
        &icc,
        &text,
        &timing_surplus,
        frame,
        b";",
        SECRET,
    ]
    .concat();
    let clean = [start, looping.as_slice(), timing, frame, b";"].concat();
    let strip = |bytes: &[u8]| strip_image_metadata(bytes).map(|stripped| stripped.bytes);
    assert_eq!(strip(&original), Ok(clean.clone()));
    assert_eq!(strip(&clean), Ok(clean));

    // Nothing after an unknown byte can be parsed.
    let damaged = [start, frame.as_slice(), &[0x77], &comment, frame, b";"].concat();
    let first_frame = [start, frame.as_slice(), b";"].concat();
    assert_eq!(strip(&damaged), Ok(first_frame));
    let no_frame = [start, [0x77].as_slice(), &comment, frame, b";"].concat();
    assert_eq!(strip(&no_frame), Err(DAMAGED.to_owned()));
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
        blob_sha256: None,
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

    let omitted = clean_history_images(&mut history);
    assert!(omitted.is_empty(), "{omitted:?}");
    assert_eq!(history[0].content, "look");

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

#[test]
fn images_that_cannot_be_cleaned_are_replaced_by_a_note() {
    let attachment = |name: &str, data_base64: String| Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "image/jpeg".into(),
        kind: AttachmentKind::Image,
        size_bytes: 1,
        path: None,
        data_base64: Some(data_base64),
        blob_sha256: None,
    };
    let heic = shale_core::encode_base64(b"\0\0\0\x18ftypheic");
    let clean = attachment(
        "ok.png",
        shale_core::encode_base64(&encoded(ImageFormat::Png)),
    );
    let mut attachments = vec![
        attachment("photo.jpg", heic),
        clean.clone(),
        attachment("broken.jpg", "not base64!".into()),
    ];
    let mut content = "look".to_owned();

    let omitted = clean_message_images(&mut content, &mut attachments);

    assert_eq!(attachments, [clean]);
    let first = "`photo.jpg` was not sent: its content is not a PNG, JPEG, WebP, or GIF image";
    let second = format!("`broken.jpg` was not sent: {DAMAGED}");
    assert_eq!(omitted, [first.to_owned(), second.clone()]);
    assert_eq!(
        content,
        format!("look\n\n[Image {first}]\n\n[Image {second}]")
    );
}

/// The decoder fills the missing part with gray, so rotating the pixels would hide the damage.
#[test]
fn cut_off_photo_is_not_rotated_into_a_complete_one() {
    let jpeg = jpeg_with_metadata(6);
    let end = jpeg
        .windows(2)
        .rposition(|pair| pair == [0xFF, 0xD9])
        .expect("end marker");
    let stripped = strip_image_metadata(&jpeg[..end - 10]).expect("metadata is removed");
    assert_eq!(stripped.reencoded_mime, None);
    assert!(!contains(&stripped.bytes, &[0xFF, 0xD9]));
}
