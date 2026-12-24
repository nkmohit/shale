//! Rebuilds ICC color profiles without the details that identify a device.
//!
//! Profiles made for one display name its maker and model, and macOS adds its serial number in
//! a private `mmod` tag. Only the values that convert colors are copied to the new profile.

use std::ops::Range;

/// Largest profile accepted. Printer profiles with large tables take a few megabytes.
pub(super) const MAX_ICC_BYTES: usize = 8 * 1024 * 1024;

const HEADER_LEN: usize = 128;
const TAG_ENTRY_LEN: usize = 12;
/// Real profiles have fewer than 40 tags.
const MAX_TAGS: usize = 256;

/// Tags that convert between device colors and the reference color space.
const COLOR_TAGS: [&[u8; 4]; 26] = [
    b"wtpt", b"bkpt", b"chad", b"cicp", b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC",
    b"kTRC", b"A2B0", b"A2B1", b"A2B2", b"B2A0", b"B2A1", b"B2A2", b"gamt", b"D2B0", b"D2B1",
    b"D2B2", b"D2B3", b"B2D0", b"B2D1", b"B2D2", b"B2D3",
];

/// Returns `profile` with only its color values, or `None` when it is unreadable or too large.
/// Cleaning a clean profile returns the same bytes.
pub(in crate::engine) fn clean_icc_profile(profile: &[u8]) -> Option<Vec<u8>> {
    if profile.len() > MAX_ICC_BYTES || profile.get(36..40)? != b"acsp" {
        return None;
    }
    let tag_count = usize::try_from(u32_at(profile, HEADER_LEN)?).ok()?;
    if tag_count > MAX_TAGS {
        return None;
    }
    let table = profile.get(HEADER_LEN + 4..)?;
    let (entries, _) = table.as_chunks::<TAG_ENTRY_LEN>();
    let entries = entries.get(..tag_count).unwrap_or(entries);

    // Both texts are required by the standard, so they are replaced, not left out.
    let is_v4 = profile[8] >= 4;
    let mut data = vec![description_tag(is_v4), copyright_tag(is_v4)];
    // Tag names with the index of their data.
    let mut tags = vec![(b"desc", 0), (b"cprt", 1)];
    // The red, green and blue curves often share their data, which is then copied once.
    let mut copied: Vec<(Range<usize>, usize)> = Vec::new();
    let mut copied_len = 0;
    for name in COLOR_TAGS {
        let Some(entry) = entries.iter().find(|entry| entry[..4] == name[..]) else {
            continue;
        };
        let start = usize::try_from(u32_at(entry, 4)?).ok()?;
        let len = usize::try_from(u32_at(entry, 8)?).ok()?;
        let range = start..start.checked_add(len)?;
        let index = if let Some((_, index)) = copied.iter().find(|(other, _)| *other == range) {
            *index
        } else {
            // Overlapping tags could otherwise make a small profile many times larger.
            copied_len += len;
            if copied_len > profile.len() {
                return None;
            }
            data.push(clean_tag(profile.get(range.clone())?)?);
            copied.push((range, data.len() - 1));
            data.len() - 1
        };
        tags.push((name, index));
    }

    let mut start = HEADER_LEN + 4 + tags.len() * TAG_ENTRY_LEN;
    let mut starts = Vec::new();
    for tag in &data {
        starts.push(start);
        start += tag.len().next_multiple_of(4);
    }
    let mut out = clean_header(profile);
    out[..4].copy_from_slice(&(start as u32).to_be_bytes());
    out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    for (name, index) in tags {
        out.extend_from_slice(name);
        out.extend_from_slice(&(starts[index] as u32).to_be_bytes());
        out.extend_from_slice(&(data[index].len() as u32).to_be_bytes());
    }
    for tag in data {
        out.extend_from_slice(&tag);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

/// Copies the header fields that affect colors. The creation date, platform, device maker and
/// model, creator and checksum are replaced by neutral values.
fn clean_header(profile: &[u8]) -> Vec<u8> {
    let mut header = vec![0; HEADER_LEN];
    // Version, then device class, color space and reference color space.
    header[8..10].copy_from_slice(&profile[8..10]);
    header[12..24].copy_from_slice(&profile[12..24]);
    // A valid date is required: 1 January 2000.
    header[24..30].copy_from_slice(&[0x07, 0xD0, 0, 1, 0, 1]);
    header[36..40].copy_from_slice(b"acsp");
    // Rendering intent, then the D50 reference white that every profile uses.
    header[64..68].copy_from_slice(&profile[64..68]);
    header[68..80].copy_from_slice(&[0, 0, 0xF6, 0xD6, 0, 1, 0, 0, 0, 0, 0xD3, 0x2D]);
    header
}

/// Copies one color tag without reserved or surplus bytes. `None` if it is not a color type.
fn clean_tag(data: &[u8]) -> Option<Vec<u8>> {
    let len = match data.get(..4)? {
        b"XYZ " => 20,
        b"curv" => 12 + 2 * usize::try_from(u32_at(data, 8)?).ok()?,
        b"para" => match data.get(8..10)? {
            [0, kind @ 0..=4] => 12 + 4 * [1, 3, 4, 5, 7][usize::from(*kind)],
            _ => return None,
        },
        // Chromatic adaptation: a 3x3 matrix.
        b"sf32" => 44,
        b"cicp" => 12,
        // Lookup tables: their layout has internal offsets, so they are copied whole.
        b"mft1" | b"mft2" | b"mAB " | b"mBA " | b"mpet" => data.len(),
        _ => return None,
    };
    let mut tag = data.get(..len)?.to_vec();
    tag.get_mut(4..8)?.fill(0);
    Some(tag)
}

fn description_tag(is_v4: bool) -> Vec<u8> {
    const TEXT: &str = "Color profile";
    if is_v4 {
        return unicode_text_tag(TEXT);
    }
    let mut tag = b"desc\0\0\0\0".to_vec();
    tag.extend_from_slice(&(TEXT.len() as u32 + 1).to_be_bytes());
    tag.extend_from_slice(TEXT.as_bytes());
    // Terminator, then empty Unicode (8 bytes) and Macintosh (3 + 67 bytes) versions.
    tag.resize(tag.len() + 1 + 8 + 70, 0);
    tag
}

fn copyright_tag(is_v4: bool) -> Vec<u8> {
    const TEXT: &str = "Not specified";
    if is_v4 {
        return unicode_text_tag(TEXT);
    }
    [b"text\0\0\0\0", TEXT.as_bytes(), b"\0"].concat()
}

/// A version 4 text tag with one entry, in US English.
fn unicode_text_tag(text: &str) -> Vec<u8> {
    let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut tag = b"mluc\0\0\0\0\0\0\0\x01\0\0\0\x0CenUS".to_vec();
    tag.extend_from_slice(&(utf16.len() as u32).to_be_bytes());
    tag.extend_from_slice(&28_u32.to_be_bytes());
    tag.extend_from_slice(&utf16);
    tag
}
