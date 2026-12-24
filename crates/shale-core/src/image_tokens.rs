//! How many prompt tokens an attached image costs, per model family.
//!
//! The width and height come from the header of the encoded image. Pixels are never
//! decoded, and only the header bytes of a base64 payload are read. A camera rotation
//! stored in EXIF is ignored: every rule below costs the same for `w x h` and `h x w`.
//!
//! The rules follow the providers' documentation as of December 2026:
//! - Anthropic: <https://platform.claude.com/docs/en/build-with-claude/vision>
//! - OpenAI: <https://developers.openai.com/api/docs/guides/images-vision>
//! - Google: <https://ai.google.dev/gemini-api/docs/image-understanding> and
//!   <https://ai.google.dev/gemini-api/docs/media-resolution>
//! - Gemma: <https://gemma.ai/models/gemma-3/>,
//!   <https://ai.google.dev/gemma/docs/gemma-3n/model_card>, and
//!   <https://ai.google.dev/gemma/docs/core/model_card_4>
//! - Mistral: <https://docs.mistral.ai/capabilities/vision/>
//!
//! Shale sends no `detail` (OpenAI) or `media_resolution` (Google), so the defaults apply.

use serde::{Deserialize, Serialize};

use crate::provider::ProviderKind;

/// Upper bound on the steps taken through JPEG segments, so a damaged file made of
/// millions of tiny segments cannot turn a header read into a scan of the whole file.
const MAX_JPEG_HEADER_STEPS: usize = 4_096;

/// Size assumed for an image whose header cannot be read: a full laptop screenshot, so
/// the estimate errs on the high side.
const ASSUMED_IMAGE_SIZE: ImageSize = ImageSize {
    width: 2_560,
    height: 1_600,
};

/// Width and height of an encoded image in pixels, both above zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageSize {
    pub width: u32,
    pub height: u32,
}

impl ImageSize {
    fn new(width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self { width, height })
    }

    /// Reads the size of a PNG, JPEG, GIF, or WebP image from its header.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        read_size(&|index| bytes.get(index).copied())
    }

    /// Same as [`Self::from_bytes`] for standard base64, decoding only the bytes it looks at.
    #[must_use]
    pub fn from_base64(data: &str) -> Option<Self> {
        let encoded = data.trim().as_bytes();
        read_size(&|index| base64_byte(encoded, index))
    }
}

/// Decodes the single byte at `index` of the data encoded in `encoded`.
fn base64_byte(encoded: &[u8], index: usize) -> Option<u8> {
    let sextet = |offset: usize| {
        let position = (index / 3).checked_mul(4)?.checked_add(offset)?;
        crate::tokens::decode_base64_val(*encoded.get(position)?)
    };
    let first = index % 3;
    let (high, low) = (sextet(first)?, sextet(first + 1)?);
    Some(match first {
        0 => (high << 2) | (low >> 4),
        1 => (high << 4) | (low >> 2),
        _ => (high << 6) | low,
    })
}

fn read_size(byte: &impl Fn(usize) -> Option<u8>) -> Option<ImageSize> {
    let matches = |start: usize, expected: &[u8]| {
        expected
            .iter()
            .enumerate()
            .all(|(offset, &b)| byte(start + offset) == Some(b))
    };
    let be16 = |at: usize| Some(u32::from(u16::from_be_bytes([byte(at)?, byte(at + 1)?])));
    let le16 = |at: usize| Some(u32::from(u16::from_le_bytes([byte(at)?, byte(at + 1)?])));
    let be32 = |at: usize| Some((be16(at)? << 16) | be16(at + 2)?);
    let le24 = |at: usize| Some(le16(at)? | (u32::from(byte(at + 2)?) << 16));

    if matches(0, b"\x89PNG\r\n\x1a\n") {
        return ImageSize::new(be32(16)?, be32(20)?);
    }
    if matches(0, b"GIF87a") || matches(0, b"GIF89a") {
        return ImageSize::new(le16(6)?, le16(8)?);
    }
    if matches(0, b"RIFF") && matches(8, b"WEBP") {
        if matches(12, b"VP8X") {
            return ImageSize::new(le24(24)? + 1, le24(27)? + 1);
        }
        if matches(12, b"VP8L") && byte(20) == Some(0x2F) {
            // Two 14-bit fields, each holding the side minus one.
            let bits = le16(21)? | (le16(23)? << 16);
            return ImageSize::new((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1);
        }
        if matches(12, b"VP8 ") && matches(23, b"\x9D\x01\x2A") {
            // The two top bits of each field are a scaling hint.
            return ImageSize::new(le16(26)? & 0x3FFF, le16(28)? & 0x3FFF);
        }
        return None;
    }
    if !matches(0, b"\xFF\xD8") {
        return None;
    }

    // JPEG: jump from segment to segment until the start-of-frame segment. EXIF and color
    // profiles in front of it can be large, but only their length fields are read.
    let mut at = 2usize;
    for _ in 0..MAX_JPEG_HEADER_STEPS {
        if byte(at)? != 0xFF {
            return None;
        }
        match byte(at + 1)? {
            // Fill byte before a marker.
            0xFF => at += 1,
            // Markers without a length field.
            0x01 | 0xD0..=0xD7 => at += 2,
            // Pixel data or end of image: no frame header came first.
            0xD9 | 0xDA => return None,
            // All start-of-frame markers. C4, C8, and CC in the same range are other tables.
            marker @ 0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return ImageSize::new(be16(at + 7)?, be16(at + 5)?);
            }
            _ => {
                let length = be16(at + 2)? as usize;
                if length < 2 {
                    return None;
                }
                at = at.checked_add(2 + length)?;
            }
        }
    }
    None
}

/// Published formula that turns an image size into prompt tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageTokenRule {
    /// Claude: one token per 28 px patch, after a resize to fit both limits.
    ClaudePatches { max_edge: u32, max_tokens: u32 },
    /// Newer OpenAI models: 32 px patches after a resize, times a per-model factor.
    OpenAiPatches {
        max_edge: u32,
        max_patches: u32,
        tokens_per_1000_patches: u32,
    },
    /// Older OpenAI models: a base cost plus a cost per 512 px tile.
    OpenAiTiles { base: u32, per_tile: u32 },
    /// Gemini before version 3: 258 tokens per tile.
    GeminiTiles,
    /// Pixtral: 16 px patches after a resize to at most 1,024 px.
    PixtralPatches,
    /// Gemini 3 and later, and Gemma: the same cost for every image.
    Flat(u32),
}

impl Default for ImageTokenRule {
    /// Rule for models without a public formula.
    ///
    /// Local vision models cost from about 600 to 6,000 tokens for a full screenshot.
    /// Patches of 28 px with the higher Claude limit stay near the top of that range,
    /// and small images still count as small.
    fn default() -> Self {
        CLAUDE_HIGH_RESOLUTION
    }
}

const CLAUDE_HIGH_RESOLUTION: ImageTokenRule = ImageTokenRule::ClaudePatches {
    max_edge: 2_576,
    max_tokens: 4_784,
};

/// Mistral publishes `w * h / 784`, which is 28 px patches, with at most 1,540 px per side.
const MISTRAL: ImageTokenRule = ImageTokenRule::ClaudePatches {
    max_edge: 1_540,
    max_tokens: 3_025,
};

const CLAUDE_STANDARD: ImageTokenRule = ImageTokenRule::ClaudePatches {
    max_edge: 1_568,
    max_tokens: 1_568,
};

impl ImageTokenRule {
    /// Picks the rule for a model.
    ///
    /// The model name decides, not the provider, because OpenRouter and other gateways
    /// serve the same models under names such as `anthropic/claude-opus-4.7`.
    #[must_use]
    pub fn for_model(provider: ProviderKind, model_id: &str) -> Self {
        let name = bare_model_name(model_id);
        let name = name.as_str();

        if let Some((_, version)) = name.split_once("claude") {
            // Higher limits start with Claude 4.7. A name without a version is a new preview.
            return if model_version(version).is_none_or(|v| v >= (4, 7)) {
                CLAUDE_HIGH_RESOLUTION
            } else {
                CLAUDE_STANDARD
            };
        }
        if let Some((_, version)) = name.split_once("gemini") {
            return if model_version(version).is_none_or(|(major, _)| major >= 3) {
                Self::Flat(1_120)
            } else {
                Self::GeminiTiles
            };
        }
        if let Some((_, version)) = name.split_once("gemma") {
            match model_version(version) {
                Some((3, _)) => return Self::Flat(256),
                // The largest budget a server can choose. The default is not documented.
                Some((4, _)) => return Self::Flat(1_120),
                _ => {}
            }
        }
        if name.contains("pixtral") {
            return Self::PixtralPatches;
        }
        if [
            "mistral-small",
            "mistral-medium",
            "mistral-large",
            "ministral",
        ]
        .iter()
        .any(|family| name.contains(family))
        {
            return MISTRAL;
        }
        openai_rule(name).unwrap_or(if provider == ProviderKind::OpenAi {
            OPENAI_NEWEST
        } else {
            Self::default()
        })
    }

    /// Estimated prompt tokens of one image. Pass `None` when its size is unknown.
    #[must_use]
    pub fn tokens(self, size: Option<ImageSize>) -> usize {
        let ImageSize { width, height } = size.unwrap_or(ASSUMED_IMAGE_SIZE);
        let tokens = match self {
            Self::ClaudePatches {
                max_edge,
                max_tokens,
            } => claude_patches(width, height, max_edge, max_tokens),
            Self::OpenAiPatches {
                max_edge,
                max_patches,
                tokens_per_1000_patches,
            } => {
                let (w, h) = fit_within(f64::from(width), f64::from(height), max_edge);
                // An image over the limit is scaled to just under it, so the limit itself
                // is a close upper bound for its patches.
                let patches = cells(w, h, 32.0).min(u64::from(max_patches));
                (patches * u64::from(tokens_per_1000_patches)).div_ceil(1_000)
            }
            Self::OpenAiTiles { base, per_tile } => {
                let (mut w, mut h) = fit_within(f64::from(width), f64::from(height), 2_048);
                let shortest = w.min(h);
                if shortest > 768.0 {
                    w = (w * 768.0 / shortest).floor();
                    h = (h * 768.0 / shortest).floor();
                }
                u64::from(base) + cells(w, h, 512.0) * u64::from(per_tile)
            }
            Self::GeminiTiles => {
                if width <= 384 && height <= 384 {
                    258
                } else {
                    // The documented crop unit is `floor(min(w, h) / 1.5)`. Without the lower
                    // bound, a thin strip would count as hundreds of tiles.
                    let crop_unit = (f64::from(width.min(height)) / 1.5).floor().max(256.0);
                    cells(f64::from(width), f64::from(height), crop_unit) * 258
                }
            }
            Self::PixtralPatches => {
                let (w, h) = fit_within(f64::from(width), f64::from(height), 1_024);
                cells(w, h, 16.0)
            }
            Self::Flat(tokens) => u64::from(tokens),
        };
        usize::try_from(tokens).unwrap_or(usize::MAX)
    }
}

/// `auto` detail keeps the original size, and the API rejects more than 30,000 patches.
const OPENAI_NEWEST: ImageTokenRule = openai_patches(65_535, 30_000, 1_200);

const fn openai_patches(
    max_edge: u32,
    max_patches: u32,
    tokens_per_1000_patches: u32,
) -> ImageTokenRule {
    ImageTokenRule::OpenAiPatches {
        max_edge,
        max_patches,
        tokens_per_1000_patches,
    }
}

/// Returns `None` when `name` is not an OpenAI vision model.
fn openai_rule(name: &str) -> Option<ImageTokenRule> {
    // The first matching prefix wins, so longer names come before the names they extend.
    const RULES: &[(&str, ImageTokenRule)] = &[
        ("gpt-4o-mini", tiles(2_833, 5_667)),
        ("gpt-4.1-mini", openai_patches(2_048, 6_144, 1_620)),
        ("gpt-4.1-nano", openai_patches(2_048, 6_144, 2_460)),
        ("o4-mini", openai_patches(2_048, 6_144, 1_720)),
        ("gpt-4", tiles(85, 170)),
        ("chatgpt-4o", tiles(85, 170)),
        ("gpt-5-mini", openai_patches(2_048, 6_144, 1_200)),
        ("gpt-5-nano", openai_patches(2_048, 6_144, 1_500)),
        ("gpt-5.1", tiles(70, 140)),
        ("gpt-5.2", openai_patches(2_048, 6_144, 1_200)),
        ("gpt-5.3", openai_patches(2_048, 6_144, 1_200)),
        ("gpt-5.4", openai_patches(2_048, 2_500, 1_200)),
        ("gpt-5.5", openai_patches(6_000, 10_000, 1_200)),
        ("gpt-5.", OPENAI_NEWEST),
        ("gpt-5", tiles(70, 140)),
        ("o1", tiles(75, 150)),
        ("o3", tiles(75, 150)),
        // Open weights: not covered by OpenAI's pricing rules.
        ("gpt-oss", CLAUDE_HIGH_RESOLUTION),
        ("gpt-", OPENAI_NEWEST),
    ];
    RULES
        .iter()
        .find(|(prefix, _)| name.starts_with(prefix))
        .map(|&(_, rule)| rule)
}

const fn tiles(base: u32, per_tile: u32) -> ImageTokenRule {
    ImageTokenRule::OpenAiTiles { base, per_tile }
}

/// Lowercase model name without the vendor that gateways put in front of it.
pub(crate) fn bare_model_name(model_id: &str) -> String {
    let name = model_id.rsplit('/').next().unwrap_or(model_id);
    name.to_ascii_lowercase()
}

/// First two numbers in a model name, skipping dates: `-opus-4-20250514` is `(4, 0)`.
pub(crate) fn model_version(name: &str) -> Option<(u32, u32)> {
    let mut numbers = name
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse::<u32>().ok())
        .filter(|&number| number < 100);
    let major = numbers.next()?;
    Some((major, numbers.next().unwrap_or(0)))
}

/// Number of `cell`-sized squares needed to cover the image.
fn cells(width: f64, height: f64, cell: f64) -> u64 {
    ((width / cell).ceil() * (height / cell).ceil()) as u64
}

/// Shrinks the image so that neither side exceeds `max_edge`; never enlarges it.
fn fit_within(width: f64, height: f64, max_edge: u32) -> (f64, f64) {
    let scale = (f64::from(max_edge) / width.max(height)).min(1.0);
    (
        (width * scale).floor().max(1.0),
        (height * scale).floor().max(1.0),
    )
}

/// Anthropic's reference algorithm: the largest size with the same aspect ratio that
/// satisfies both limits, found by binary search along the long edge.
fn claude_patches(width: u32, height: u32, max_edge: u32, max_tokens: u32) -> u64 {
    let per_side = |side: u32| u64::from(side.div_ceil(28));
    let patches = |w: u32, h: u32| per_side(w) * per_side(h);
    let fits = |w: u32, h: u32| {
        per_side(w.max(h)) * 28 <= u64::from(max_edge) && patches(w, h) <= u64::from(max_tokens)
    };
    let (long, short) = (width.max(height), width.min(height));
    if fits(long, short) {
        return patches(long, short);
    }

    let aspect_ratio = f64::from(long) / f64::from(short);
    let short_for = |long: u32| ((f64::from(long) / aspect_ratio).round_ties_even() as u32).max(1);
    let (mut low, mut high) = (1u32, long);
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if fits(middle, short_for(middle)) {
            low = middle;
        } else {
            high = middle;
        }
    }
    patches(low, short_for(low))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode_base64;

    const fn size(width: u32, height: u32) -> ImageSize {
        ImageSize { width, height }
    }

    fn tokens(provider: ProviderKind, model: &str, width: u32, height: u32) -> usize {
        ImageTokenRule::for_model(provider, model).tokens(Some(size(width, height)))
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0DIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    /// A JPEG header whose frame segment follows `metadata_bytes` of EXIF.
    fn jpeg(width: u16, height: u16, metadata_bytes: u16) -> Vec<u8> {
        let mut bytes = b"\xFF\xD8\xFF\xE1".to_vec();
        bytes.extend((metadata_bytes + 2).to_be_bytes());
        // Looks like a frame header, and must not be taken for one.
        bytes.extend(std::iter::repeat_n(0xC0, usize::from(metadata_bytes)));
        // A Huffman table (C4) shares the marker range of the frame headers.
        bytes.extend(b"\xFF\xC4\0\x04\0\0\xFF\xFF\xC2\0\x11\x08");
        bytes.extend(height.to_be_bytes());
        bytes.extend(width.to_be_bytes());
        bytes
    }

    #[test]
    fn reads_the_size_from_every_supported_header() {
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\0\0\0\0".to_vec();
        vp8x.extend([0xFF, 0x09, 0, 0x3F, 0x06, 0]);
        let mut vp8l = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2F".to_vec();
        vp8l.extend((2_559u32 | (1_599 << 14)).to_le_bytes());
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9D\x01\x2A".to_vec();
        vp8.extend(2_560u16.to_le_bytes());
        vp8.extend(1_600u16.to_le_bytes());
        let mut gif = b"GIF89a".to_vec();
        gif.extend(2_560u16.to_le_bytes());
        gif.extend(1_600u16.to_le_bytes());

        for (name, bytes) in [
            ("png", png(2_560, 1_600)),
            ("jpeg", jpeg(2_560, 1_600, 60_000)),
            ("gif", gif),
            ("webp extended", vp8x),
            ("webp lossless", vp8l),
            ("webp lossy", vp8),
        ] {
            let expected = Some(size(2_560, 1_600));
            assert_eq!(ImageSize::from_bytes(&bytes), expected, "{name}");
            let encoded = encode_base64(&bytes);
            assert_eq!(ImageSize::from_base64(&encoded), expected, "{name} base64");

            for cut in 0..bytes.len().min(30) {
                assert_eq!(ImageSize::from_bytes(&bytes[..cut]), None, "{name} {cut}");
            }
        }
    }

    #[test]
    fn damaged_headers_have_no_size() {
        assert_eq!(ImageSize::from_bytes(b"%PDF-1.7"), None);
        assert_eq!(ImageSize::from_bytes(&png(0, 1_600)), None);
        assert_eq!(ImageSize::from_base64("not base64 at all!"), None);
        // Pixel data before a frame header, a zero segment length, and endless fill bytes.
        assert_eq!(ImageSize::from_bytes(b"\xFF\xD8\xFF\xDA\0\x02"), None);
        assert_eq!(ImageSize::from_bytes(b"\xFF\xD8\xFF\xE0\0\0\0\0"), None);
        let mut fill = b"\xFF\xD8".to_vec();
        fill.resize(100_000, 0xFF);
        assert_eq!(ImageSize::from_bytes(&fill), None);
    }

    #[test]
    fn claude_costs_match_the_published_table() {
        // (width, height, standard tier, high-resolution tier)
        for (width, height, standard, high) in [
            (200, 200, 64, 64),
            (1_000, 1_000, 1_296, 1_296),
            (1_092, 1_092, 1_521, 1_521),
            (1_920, 1_080, 1_560, 2_691),
            (2_000, 1_500, 1_564, 3_888),
            (3_840, 2_160, 1_560, 4_784),
        ] {
            for (model, expected) in [
                ("claude-haiku-4-5-20251001", standard),
                ("claude-opus-4-20250514", standard),
                ("claude-3-7-sonnet-latest", standard),
                ("claude-opus-4-7", high),
                ("claude-opus-5-6", high),
                ("claude-mythos-preview", high),
            ] {
                let actual = tokens(ProviderKind::Anthropic, model, width, height);
                assert_eq!(actual, expected, "{model} {width}x{height}");
                let rotated = tokens(ProviderKind::Anthropic, model, height, width);
                assert_eq!(rotated, expected, "{model} rotated");
            }
        }
    }

    #[test]
    fn openai_costs_match_the_published_examples() {
        let openai = |model, w, h| tokens(ProviderKind::OpenAi, model, w, h);
        assert_eq!(openai("gpt-4o", 2_560, 1_600), 85 + 6 * 170);
        assert_eq!(openai("gpt-4.1", 1_024, 1_024), 85 + 4 * 170);
        assert_eq!(openai("gpt-4o-mini", 512, 512), 2_833 + 5_667);
        assert_eq!(openai("gpt-5.1", 2_560, 1_600), 70 + 6 * 140);
        assert_eq!(openai("gpt-6-astra", 1_024, 1_024), 1_229);
        assert_eq!(openai("gpt-6-astra", 4_096, 512), 2_458);
        assert_eq!(openai("gpt-5.4", 2_048, 2_048), 3_000);
        assert_eq!(openai("a-future-model", 1_024, 1_024), 1_229);
    }

    #[test]
    fn gemini_costs_match_the_published_rules() {
        let google = |model, w, h| tokens(ProviderKind::Google, model, w, h);
        assert_eq!(google("gemini-2.5-flash", 384, 384), 258);
        assert_eq!(google("gemini-2.5-flash", 960, 540), 6 * 258);
        assert_eq!(google("gemini-2.5-flash", 4_000, 10), 16 * 258);
        assert_eq!(google("gemini-3-pro-preview", 960, 540), 1_120);
        assert_eq!(google("gemini-flash-latest", 200, 200), 1_120);
    }

    #[test]
    fn gemma_costs_match_the_model_cards() {
        for (provider, model) in [
            (ProviderKind::Ollama, "gemma3:4b"),
            (ProviderKind::LmStudio, "google/gemma-3-12b"),
            (ProviderKind::OpenRouter, "google/gemma-3-27b-it"),
            (ProviderKind::Ollama, "gemma3n:e4b"),
        ] {
            assert_eq!(tokens(provider, model, 2_560, 1_600), 256, "{model}");
        }
        let gemma_4 = tokens(ProviderKind::Ollama, "gemma4:31b", 2_560, 1_600);
        assert_eq!(gemma_4, 1_120);
    }

    #[test]
    fn mistral_costs_match_the_published_formulas() {
        let mistral = |model, w, h| tokens(ProviderKind::OpenAiCompatible, model, w, h);
        assert_eq!(mistral("mistral-small-latest", 1_540, 1_540), 3_025);
        assert_eq!(mistral("mistral-large-2512", 4_000, 4_000), 3_025);
        let screenshot = mistral("mistralai/mistral-small-3.2-24b-instruct", 2_560, 1_600);
        assert!((1_880..=1_930).contains(&screenshot), "{screenshot}");
        assert_eq!(mistral("pixtral-12b", 1_024, 1_024), 4_096);
        assert_eq!(mistral("pixtral-large-latest", 4_096, 4_096), 4_096);
    }

    #[test]
    fn gateways_use_the_rule_of_the_model_they_serve() {
        let rule = ImageTokenRule::for_model;
        assert_eq!(
            rule(ProviderKind::OpenRouter, "anthropic/claude-sonnet-4.5"),
            CLAUDE_STANDARD
        );
        assert_eq!(
            rule(ProviderKind::OpenAiCompatible, "openai/gpt-4o"),
            tiles(85, 170)
        );
        assert_eq!(
            rule(ProviderKind::OpenRouter, "google/gemini-2.5-pro"),
            ImageTokenRule::GeminiTiles
        );
    }

    #[test]
    fn unknown_models_and_sizes_are_estimated_high() {
        let local = ImageTokenRule::for_model(ProviderKind::Ollama, "llava:7b");
        assert_eq!(local, ImageTokenRule::default());
        assert!(local.tokens(None) >= 4_000);
        assert!(local.tokens(Some(size(100, 100))) < 50);
        for model in ["claude-haiku-4-5", "gpt-4o", "gemini-2.5-pro"] {
            let rule = ImageTokenRule::for_model(ProviderKind::OpenRouter, model);
            assert!(rule.tokens(None) >= 1_000, "{model}");
        }
    }

    #[test]
    fn extreme_sizes_do_not_overflow() {
        for model in ["claude-opus-5", "gpt-4o", "gpt-6", "gemini-2.5-pro"] {
            let rule = ImageTokenRule::for_model(ProviderKind::OpenRouter, model);
            for extreme in [size(u32::MAX, u32::MAX), size(u32::MAX, 1), size(1, 1)] {
                assert!(rule.tokens(Some(extreme)) > 0, "{model} {extreme:?}");
            }
        }
    }
}
