//! Design tokens, light/dark built-in themes, and Zed theme JSON importer.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::error::{CoreError, CoreResult};
use crate::theme_contrast::ThemeContrastReport;

/// Largest Zed theme document that is imported. Real theme families are far below this.
pub const MAX_ZED_THEME_JSON_BYTES: usize = 2 * 1024 * 1024;

/// Light or dark visual appearance of a theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeAppearance {
    Light,
    Dark,
}

/// 8-bit sRGBA color value serialized as `#RRGGBB` or `#RRGGBBAA`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl RgbaColor {
    /// Constructs an opaque RGB color (`a = 255`).
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Constructs an RGBA color.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` (with or without leading `#`).
    pub fn from_hex(input: &str) -> CoreResult<Self> {
        let hex = input.trim().strip_prefix('#').unwrap_or(input.trim());
        if !hex.is_ascii() {
            return Err(CoreError::InvalidColor(input.to_owned()));
        }
        match hex.len() {
            3 => {
                let r = parse_hex_nibble(hex.as_bytes()[0], input)?;
                let g = parse_hex_nibble(hex.as_bytes()[1], input)?;
                let b = parse_hex_nibble(hex.as_bytes()[2], input)?;
                Ok(Self::rgb(r * 17, g * 17, b * 17))
            }
            4 => {
                let r = parse_hex_nibble(hex.as_bytes()[0], input)?;
                let g = parse_hex_nibble(hex.as_bytes()[1], input)?;
                let b = parse_hex_nibble(hex.as_bytes()[2], input)?;
                let a = parse_hex_nibble(hex.as_bytes()[3], input)?;
                Ok(Self::rgba(r * 17, g * 17, b * 17, a * 17))
            }
            6 => {
                let r = parse_hex_byte(&hex[0..2], input)?;
                let g = parse_hex_byte(&hex[2..4], input)?;
                let b = parse_hex_byte(&hex[4..6], input)?;
                Ok(Self::rgb(r, g, b))
            }
            8 => {
                let r = parse_hex_byte(&hex[0..2], input)?;
                let g = parse_hex_byte(&hex[2..4], input)?;
                let b = parse_hex_byte(&hex[4..6], input)?;
                let a = parse_hex_byte(&hex[6..8], input)?;
                Ok(Self::rgba(r, g, b, a))
            }
            _ => Err(CoreError::InvalidColor(input.to_owned())),
        }
    }

    /// Formats the color as `#rrggbb` when opaque or `#rrggbbaa` when translucent.
    #[must_use]
    pub fn to_hex(&self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }

    /// Returns packed `0x00RRGGBB`.
    #[must_use]
    pub const fn to_u32_rgb(&self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    /// Returns packed `0xRRGGBBAA`.
    #[must_use]
    pub const fn to_u32_rgba(&self) -> u32 {
        ((self.r as u32) << 24) | ((self.g as u32) << 16) | ((self.b as u32) << 8) | (self.a as u32)
    }

    /// Returns normalized `[r, g, b, a]` channels in `0.0..=1.0`.
    #[must_use]
    pub fn to_f32_rgba(&self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }

    /// Computes WCAG 2.1 relative luminance in `0.0..=1.0` from the sRGB channels.
    #[must_use]
    pub fn relative_luminance(&self) -> f64 {
        fn linearize(channel: u8) -> f64 {
            let srgb = f64::from(channel) / 255.0;
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linearize(self.r) + 0.7152 * linearize(self.g) + 0.0722 * linearize(self.b)
    }

    /// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) between two opaque sRGB colors.
    #[must_use]
    pub fn contrast_ratio(&self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }

    /// Composites `self` over opaque `background` using standard source-over alpha blending.
    #[must_use]
    pub fn composite_over(self, background: Self) -> Self {
        if self.a == 255 {
            return self;
        }
        let alpha = f64::from(self.a) / 255.0;
        let inv = 1.0 - alpha;
        let blend = |f: u8, b: u8| -> u8 {
            (f64::from(f) * alpha + f64::from(b) * inv)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self::rgb(
            blend(self.r, background.r),
            blend(self.g, background.g),
            blend(self.b, background.b),
        )
    }

    /// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) of `self` after compositing over `background`.
    #[must_use]
    pub fn contrast_ratio_over(self, background: Self) -> f64 {
        self.composite_over(background).contrast_ratio(background)
    }
}

impl fmt::Display for RgbaColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for RgbaColor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for RgbaColor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::from_hex(&raw).map_err(serde::de::Error::custom)
    }
}

fn parse_hex_nibble(byte: u8, original: &str) -> CoreResult<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(CoreError::InvalidColor(original.to_owned())),
    }
}

fn parse_hex_byte(pair: &str, original: &str) -> CoreResult<u8> {
    u8::from_str_radix(pair, 16).map_err(|_| CoreError::InvalidColor(original.to_owned()))
}

/// Syntax highlighting palette for fenced code blocks and inline code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxColors {
    pub keyword: RgbaColor,
    pub string: RgbaColor,
    pub comment: RgbaColor,
    pub function: RgbaColor,
    pub type_name: RgbaColor,
    pub number: RgbaColor,
    pub operator: RgbaColor,
    pub constant: RgbaColor,
    pub variable: RgbaColor,
    pub punctuation: RgbaColor,
}

/// Typography design tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypographyTokens {
    pub sans_font: String,
    pub mono_font: String,
    pub prose_size_px: f32,
    pub code_size_px: f32,
    pub line_height: f32,
}

impl Default for TypographyTokens {
    fn default() -> Self {
        Self {
            sans_font: "Inter".into(),
            mono_font: "JetBrains Mono".into(),
            prose_size_px: 14.0,
            code_size_px: 13.0,
            line_height: 1.55,
        }
    }
}

/// Spacing, corner radius, and hairline border tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutTokens {
    pub grid_unit_px: f32,
    pub radius_px: f32,
    pub border_width_px: f32,
}

impl Default for LayoutTokens {
    fn default() -> Self {
        Self {
            grid_unit_px: 4.0,
            radius_px: 8.0,
            border_width_px: 1.0,
        }
    }
}

/// Complete visual theme definition consumed by `shale-ui`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShaleThemeTokens {
    pub name: String,
    pub appearance: ThemeAppearance,
    pub background: RgbaColor,
    pub surface: RgbaColor,
    pub elevated_surface: RgbaColor,
    pub border: RgbaColor,
    pub border_subtle: RgbaColor,
    pub text: RgbaColor,
    pub text_muted: RgbaColor,
    pub text_accent: RgbaColor,
    pub accent: RgbaColor,
    pub accent_foreground: RgbaColor,
    pub selection: RgbaColor,
    pub success: RgbaColor,
    pub warning: RgbaColor,
    pub error: RgbaColor,
    pub syntax: SyntaxColors,
    pub typography: TypographyTokens,
    pub layout: LayoutTokens,
}

impl ShaleThemeTokens {
    /// Built-in paper-stone light theme with unified warm-stone ink and Shale Indigo accent.
    #[must_use]
    pub fn shale_light() -> Self {
        Self {
            name: "Shale Light".into(),
            appearance: ThemeAppearance::Light,
            background: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
            surface: RgbaColor::rgb(0xF6, 0xF6, 0xF4),
            elevated_surface: RgbaColor::rgb(0xE9, 0xE9, 0xE6),
            border: RgbaColor::rgb(0xE3, 0xE3, 0xDF),
            border_subtle: RgbaColor::rgb(0xED, 0xED, 0xEA),
            text: RgbaColor::rgb(0x1B, 0x1A, 0x17),
            text_muted: RgbaColor::rgb(0x57, 0x56, 0x51),
            text_accent: RgbaColor::rgb(0x3B, 0x45, 0xC2),
            accent: RgbaColor::rgb(0x4A, 0x55, 0xD6),
            accent_foreground: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
            selection: RgbaColor::rgba(0x4A, 0x55, 0xD6, 0x26),
            success: RgbaColor::rgb(0x1A, 0x76, 0x45),
            warning: RgbaColor::rgb(0x90, 0x5C, 0x15),
            error: RgbaColor::rgb(0xBF, 0x33, 0x33),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0x69, 0x3F, 0xCC),
                string: RgbaColor::rgb(0x28, 0x73, 0x47),
                comment: RgbaColor::rgb(0x66, 0x65, 0x60),
                function: RgbaColor::rgb(0x30, 0x46, 0xC9),
                type_name: RgbaColor::rgb(0x0E, 0x74, 0x6A),
                number: RgbaColor::rgb(0xA6, 0x4F, 0x16),
                operator: RgbaColor::rgb(0x4A, 0x49, 0x44),
                constant: RgbaColor::rgb(0x98, 0x58, 0x0F),
                variable: RgbaColor::rgb(0x1B, 0x1A, 0x17),
                punctuation: RgbaColor::rgb(0x65, 0x64, 0x5E),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Built-in cool-stone dark theme with Shale Indigo accent.
    #[must_use]
    pub fn shale_dark() -> Self {
        Self {
            name: "Shale Dark".into(),
            appearance: ThemeAppearance::Dark,
            background: RgbaColor::rgb(0x0F, 0x10, 0x13),
            surface: RgbaColor::rgb(0x13, 0x14, 0x18),
            elevated_surface: RgbaColor::rgb(0x1E, 0x20, 0x26),
            border: RgbaColor::rgb(0x25, 0x27, 0x2E),
            border_subtle: RgbaColor::rgb(0x1D, 0x1F, 0x25),
            text: RgbaColor::rgb(0xE8, 0xE9, 0xED),
            text_muted: RgbaColor::rgb(0x97, 0x9B, 0xA8),
            text_accent: RgbaColor::rgb(0x95, 0xA2, 0xFF),
            accent: RgbaColor::rgb(0x7C, 0x8C, 0xFF),
            accent_foreground: RgbaColor::rgb(0x0F, 0x10, 0x13),
            selection: RgbaColor::rgba(0x7C, 0x8C, 0xFF, 0x33),
            success: RgbaColor::rgb(0x4F, 0xD1, 0x8B),
            warning: RgbaColor::rgb(0xE8, 0xB0, 0x4B),
            error: RgbaColor::rgb(0xF0, 0x6A, 0x6A),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0xB7, 0x9C, 0xFF),
                string: RgbaColor::rgb(0x9B, 0xD8, 0xA4),
                comment: RgbaColor::rgb(0x84, 0x88, 0x95),
                function: RgbaColor::rgb(0x8F, 0xB4, 0xFF),
                type_name: RgbaColor::rgb(0x6F, 0xD3, 0xC7),
                number: RgbaColor::rgb(0xF0, 0xA4, 0x6A),
                operator: RgbaColor::rgb(0xA9, 0xAD, 0xB8),
                constant: RgbaColor::rgb(0xF2, 0xC2, 0x7B),
                variable: RgbaColor::rgb(0xDA, 0xDC, 0xE2),
                punctuation: RgbaColor::rgb(0x8A, 0x8F, 0x9C),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Catppuccin Mocha dark community palette.
    #[must_use]
    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "Catppuccin Mocha".into(),
            appearance: ThemeAppearance::Dark,
            background: RgbaColor::rgb(0x1E, 0x1E, 0x2E),
            surface: RgbaColor::rgb(0x18, 0x18, 0x25),
            elevated_surface: RgbaColor::rgb(0x31, 0x32, 0x44),
            border: RgbaColor::rgb(0x45, 0x47, 0x5A),
            border_subtle: RgbaColor::rgb(0x31, 0x32, 0x44),
            text: RgbaColor::rgb(0xCD, 0xD6, 0xF4),
            text_muted: RgbaColor::rgb(0xA6, 0xAD, 0xC8),
            text_accent: RgbaColor::rgb(0xCB, 0xA6, 0xF7),
            accent: RgbaColor::rgb(0xCB, 0xA6, 0xF7),
            accent_foreground: RgbaColor::rgb(0x1E, 0x1E, 0x2E),
            selection: RgbaColor::rgba(0xCB, 0xA6, 0xF7, 0x33),
            success: RgbaColor::rgb(0xA6, 0xE3, 0xA1),
            warning: RgbaColor::rgb(0xF9, 0xE2, 0xAF),
            error: RgbaColor::rgb(0xF3, 0x8B, 0xA8),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0xCB, 0xA6, 0xF7),
                string: RgbaColor::rgb(0xA6, 0xE3, 0xA1),
                comment: RgbaColor::rgb(0x99, 0x9D, 0xAD),
                function: RgbaColor::rgb(0x89, 0xB4, 0xFA),
                type_name: RgbaColor::rgb(0xF9, 0xE2, 0xAF),
                number: RgbaColor::rgb(0xFA, 0xB3, 0x87),
                operator: RgbaColor::rgb(0x89, 0xDC, 0xEB),
                constant: RgbaColor::rgb(0xFA, 0xB3, 0x87),
                variable: RgbaColor::rgb(0xCD, 0xD6, 0xF4),
                punctuation: RgbaColor::rgb(0x97, 0x9D, 0xB5),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Gruvbox Dark community palette.
    #[must_use]
    pub fn gruvbox_dark() -> Self {
        Self {
            name: "Gruvbox Dark".into(),
            appearance: ThemeAppearance::Dark,
            background: RgbaColor::rgb(0x28, 0x28, 0x28),
            surface: RgbaColor::rgb(0x1D, 0x20, 0x21),
            elevated_surface: RgbaColor::rgb(0x3C, 0x38, 0x36),
            border: RgbaColor::rgb(0x50, 0x49, 0x45),
            border_subtle: RgbaColor::rgb(0x3C, 0x38, 0x36),
            text: RgbaColor::rgb(0xEB, 0xDB, 0xB2),
            text_muted: RgbaColor::rgb(0xBD, 0xAE, 0x93),
            text_accent: RgbaColor::rgb(0xFA, 0xBD, 0x2F),
            accent: RgbaColor::rgb(0xFA, 0xBD, 0x2F),
            accent_foreground: RgbaColor::rgb(0x28, 0x28, 0x28),
            selection: RgbaColor::rgba(0xFA, 0xBD, 0x2F, 0x33),
            success: RgbaColor::rgb(0xB8, 0xBB, 0x26),
            warning: RgbaColor::rgb(0xFE, 0x80, 0x19),
            error: RgbaColor::rgb(0xFC, 0x80, 0x71),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0xFC, 0x80, 0x71),
                string: RgbaColor::rgb(0xB8, 0xBB, 0x26),
                comment: RgbaColor::rgb(0xAE, 0xA3, 0x97),
                function: RgbaColor::rgb(0x8E, 0xC0, 0x7C),
                type_name: RgbaColor::rgb(0xFA, 0xBD, 0x2F),
                number: RgbaColor::rgb(0xD7, 0x91, 0xA4),
                operator: RgbaColor::rgb(0xFE, 0x80, 0x19),
                constant: RgbaColor::rgb(0xD7, 0x91, 0xA4),
                variable: RgbaColor::rgb(0xEB, 0xDB, 0xB2),
                punctuation: RgbaColor::rgb(0xBD, 0xAE, 0x93),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Tokyo Night dark community palette.
    #[must_use]
    pub fn tokyo_night() -> Self {
        Self {
            name: "Tokyo Night".into(),
            appearance: ThemeAppearance::Dark,
            background: RgbaColor::rgb(0x1A, 0x1B, 0x26),
            surface: RgbaColor::rgb(0x16, 0x16, 0x1E),
            elevated_surface: RgbaColor::rgb(0x29, 0x2E, 0x42),
            border: RgbaColor::rgb(0x3B, 0x42, 0x61),
            border_subtle: RgbaColor::rgb(0x24, 0x28, 0x3B),
            text: RgbaColor::rgb(0xC0, 0xCA, 0xF5),
            text_muted: RgbaColor::rgb(0x9A, 0xA5, 0xCE),
            text_accent: RgbaColor::rgb(0x7A, 0xA2, 0xF7),
            accent: RgbaColor::rgb(0x7A, 0xA2, 0xF7),
            accent_foreground: RgbaColor::rgb(0x1A, 0x1B, 0x26),
            selection: RgbaColor::rgba(0x7A, 0xA2, 0xF7, 0x33),
            success: RgbaColor::rgb(0x9E, 0xCE, 0x6A),
            warning: RgbaColor::rgb(0xE0, 0xAF, 0x68),
            error: RgbaColor::rgb(0xF7, 0x76, 0x8E),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0xBB, 0x9A, 0xF7),
                string: RgbaColor::rgb(0x9E, 0xCE, 0x6A),
                comment: RgbaColor::rgb(0x8F, 0x97, 0xB9),
                function: RgbaColor::rgb(0x7A, 0xA2, 0xF7),
                type_name: RgbaColor::rgb(0x2A, 0xC3, 0xDE),
                number: RgbaColor::rgb(0xFF, 0x9E, 0x64),
                operator: RgbaColor::rgb(0x89, 0xDD, 0xFF),
                constant: RgbaColor::rgb(0xFF, 0x9E, 0x64),
                variable: RgbaColor::rgb(0xC0, 0xCA, 0xF5),
                punctuation: RgbaColor::rgb(0x95, 0x9A, 0xB8),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Rosé Pine Dawn light community palette.
    #[must_use]
    pub fn rose_pine_dawn() -> Self {
        Self {
            name: "Rosé Pine Dawn".into(),
            appearance: ThemeAppearance::Light,
            background: RgbaColor::rgb(0xFA, 0xF4, 0xED),
            surface: RgbaColor::rgb(0xFF, 0xFA, 0xF3),
            elevated_surface: RgbaColor::rgb(0xF2, 0xE9, 0xE1),
            border: RgbaColor::rgb(0xDF, 0xDA, 0xD9),
            border_subtle: RgbaColor::rgb(0xF4, 0xED, 0xE8),
            text: RgbaColor::rgb(0x57, 0x52, 0x79),
            text_muted: RgbaColor::rgb(0x63, 0x5F, 0x7A),
            text_accent: RgbaColor::rgb(0x28, 0x69, 0x83),
            accent: RgbaColor::rgb(0x28, 0x69, 0x83),
            accent_foreground: RgbaColor::rgb(0xFA, 0xF4, 0xED),
            selection: RgbaColor::rgba(0x90, 0x7A, 0xA9, 0x26),
            success: RgbaColor::rgb(0x28, 0x69, 0x83),
            warning: RgbaColor::rgb(0x93, 0x5B, 0x0F),
            error: RgbaColor::rgb(0xA1, 0x4D, 0x65),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0x28, 0x69, 0x83),
                string: RgbaColor::rgb(0x90, 0x5D, 0x18),
                comment: RgbaColor::rgb(0x6B, 0x65, 0x79),
                function: RgbaColor::rgb(0xA1, 0x4D, 0x65),
                type_name: RgbaColor::rgb(0x41, 0x6F, 0x77),
                number: RgbaColor::rgb(0x75, 0x5E, 0x91),
                operator: RgbaColor::rgb(0x66, 0x62, 0x7D),
                constant: RgbaColor::rgb(0x75, 0x5E, 0x91),
                variable: RgbaColor::rgb(0x57, 0x52, 0x79),
                punctuation: RgbaColor::rgb(0x66, 0x62, 0x7D),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Built-in WCAG AAA high-contrast dark theme (`>= 7.0:1` primary text, `>= 4.5:1` muted text & borders).
    #[must_use]
    pub fn shale_high_contrast_dark() -> Self {
        Self {
            name: "Shale High-Contrast Dark".into(),
            appearance: ThemeAppearance::Dark,
            background: RgbaColor::rgb(0x00, 0x00, 0x00),
            surface: RgbaColor::rgb(0x0A, 0x0B, 0x0E),
            elevated_surface: RgbaColor::rgb(0x14, 0x16, 0x1C),
            border: RgbaColor::rgb(0x9E, 0xA4, 0xB8),
            border_subtle: RgbaColor::rgb(0x78, 0x7F, 0x96),
            text: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
            text_muted: RgbaColor::rgb(0xC8, 0xCD, 0xD9),
            text_accent: RgbaColor::rgb(0x9B, 0xB2, 0xFF),
            accent: RgbaColor::rgb(0x8F, 0xA8, 0xFF),
            accent_foreground: RgbaColor::rgb(0x00, 0x00, 0x00),
            selection: RgbaColor::rgba(0x8F, 0xA8, 0xFF, 0x4D),
            success: RgbaColor::rgb(0x5F, 0xF2, 0xA0),
            warning: RgbaColor::rgb(0xFF, 0xD1, 0x66),
            error: RgbaColor::rgb(0xFF, 0x7A, 0x7A),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0xD2, 0xBC, 0xFF),
                string: RgbaColor::rgb(0x8C, 0xF5, 0xB2),
                comment: RgbaColor::rgb(0xB0, 0xB6, 0xC6),
                function: RgbaColor::rgb(0x9B, 0xC4, 0xFF),
                type_name: RgbaColor::rgb(0x76, 0xEC, 0xE0),
                number: RgbaColor::rgb(0xFF, 0xBD, 0x80),
                operator: RgbaColor::rgb(0xE0, 0xE4, 0xEE),
                constant: RgbaColor::rgb(0xFF, 0xD7, 0x8A),
                variable: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
                punctuation: RgbaColor::rgb(0xC8, 0xCD, 0xD9),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }

    /// Built-in WCAG AAA high-contrast light theme (`>= 7.0:1` primary text, `>= 4.5:1` muted text & borders).
    #[must_use]
    pub fn shale_high_contrast_light() -> Self {
        Self {
            name: "Shale High-Contrast Light".into(),
            appearance: ThemeAppearance::Light,
            background: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
            surface: RgbaColor::rgb(0xF5, 0xF6, 0xF8),
            elevated_surface: RgbaColor::rgb(0xE8, 0xEB, 0xF0),
            border: RgbaColor::rgb(0x4A, 0x4F, 0x5C),
            border_subtle: RgbaColor::rgb(0x62, 0x68, 0x78),
            text: RgbaColor::rgb(0x00, 0x00, 0x00),
            text_muted: RgbaColor::rgb(0x3A, 0x3E, 0x4A),
            text_accent: RgbaColor::rgb(0x1A, 0x27, 0x9E),
            accent: RgbaColor::rgb(0x1D, 0x2C, 0xB0),
            accent_foreground: RgbaColor::rgb(0xFF, 0xFF, 0xFF),
            selection: RgbaColor::rgba(0x1D, 0x2C, 0xB0, 0x2E),
            success: RgbaColor::rgb(0x0E, 0x6B, 0x3A),
            warning: RgbaColor::rgb(0x8A, 0x53, 0x00),
            error: RgbaColor::rgb(0xB0, 0x19, 0x19),
            syntax: SyntaxColors {
                keyword: RgbaColor::rgb(0x4B, 0x1D, 0xA8),
                string: RgbaColor::rgb(0x0E, 0x63, 0x34),
                comment: RgbaColor::rgb(0x4A, 0x4F, 0x5C),
                function: RgbaColor::rgb(0x16, 0x29, 0x9E),
                type_name: RgbaColor::rgb(0x06, 0x5B, 0x54),
                number: RgbaColor::rgb(0x8C, 0x3A, 0x00),
                operator: RgbaColor::rgb(0x1F, 0x23, 0x2B),
                constant: RgbaColor::rgb(0x7D, 0x43, 0x00),
                variable: RgbaColor::rgb(0x00, 0x00, 0x00),
                punctuation: RgbaColor::rgb(0x3A, 0x3E, 0x4A),
            },
            typography: TypographyTokens::default(),
            layout: LayoutTokens::default(),
        }
    }
}

/// Returns curated built-in community palettes (`Catppuccin Mocha`, `Gruvbox Dark`,
/// `Tokyo Night`, and `Rosé Pine Dawn`) alongside [`ShaleThemeTokens::shale_dark`]
/// and [`ShaleThemeTokens::shale_light`].
#[must_use]
pub fn builtin_community_themes() -> Vec<ShaleThemeTokens> {
    vec![
        ShaleThemeTokens::catppuccin_mocha(),
        ShaleThemeTokens::gruvbox_dark(),
        ShaleThemeTokens::tokyo_night(),
        ShaleThemeTokens::rose_pine_dawn(),
    ]
}

/// Returns all 8 built-in themes (`Shale Dark`, `Shale Light`, `Shale High-Contrast Dark`,
/// `Shale High-Contrast Light`, `Catppuccin Mocha`, `Gruvbox Dark`, `Tokyo Night`, and
/// `Rosé Pine Dawn`).
#[must_use]
pub fn builtin_themes() -> Vec<ShaleThemeTokens> {
    let mut themes = Vec::with_capacity(8);
    themes.push(ShaleThemeTokens::shale_dark());
    themes.push(ShaleThemeTokens::shale_light());
    themes.push(ShaleThemeTokens::shale_high_contrast_dark());
    themes.push(ShaleThemeTokens::shale_high_contrast_light());
    themes.extend(builtin_community_themes());
    themes
}

/// Imports one or more themes from a standard Zed theme family JSON or JSONC document.
///
/// Supports JSONC `//` line comments, `/* ... */` block comments, and trailing commas.
/// Missing or fully transparent keys gracefully fall back to secondary Zed keys or
/// inherit sensible defaults from [`ShaleThemeTokens::shale_dark`] or
/// [`ShaleThemeTokens::shale_light`] according to each theme's `appearance`, or to the lightness
/// of its background when `appearance` is missing.
///
/// Colors that could not be read are corrected. [`import_zed_themes`] also reports which.
pub fn import_zed_theme_json(json: &str) -> CoreResult<Vec<ShaleThemeTokens>> {
    Ok(import_zed_themes(json)?
        .into_iter()
        .map(|theme| theme.tokens)
        .collect())
}

/// A theme read from a Zed theme document.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedZedTheme {
    /// The theme, with unreadable colors already corrected.
    pub tokens: ShaleThemeTokens,
    /// What was corrected, for telling the user.
    pub contrast: ThemeContrastReport,
}

/// Same as [`import_zed_theme_json`], but also reports the colors that were corrected.
///
/// Documents above [`MAX_ZED_THEME_JSON_BYTES`] are rejected. Parsing can still take a while,
/// so do not call this on the UI thread.
pub fn import_zed_themes(json: &str) -> CoreResult<Vec<ImportedZedTheme>> {
    if json.len() > MAX_ZED_THEME_JSON_BYTES {
        return Err(CoreError::InvalidThemeJson(format!(
            "the document is larger than {} MiB",
            MAX_ZED_THEME_JSON_BYTES / (1024 * 1024)
        )));
    }
    let cleaned = strip_jsonc(json)?;
    let root: Value = serde_json::from_str(&cleaned)
        .map_err(|e| CoreError::InvalidThemeJson(format!("failed to parse JSON: {e}")))?;

    let themes_arr = root
        .get("themes")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreError::InvalidThemeJson("missing top-level \"themes\" array".into()))?;

    if themes_arr.is_empty() {
        return Err(CoreError::InvalidThemeJson(
            "\"themes\" array must contain at least one theme".into(),
        ));
    }

    let family_name = root
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Imported Theme");

    let mut result = Vec::with_capacity(themes_arr.len());

    for (idx, entry) in themes_arr.iter().enumerate() {
        let obj = entry.as_object().ok_or_else(|| {
            CoreError::InvalidThemeJson(format!("themes[{idx}] must be a JSON object"))
        })?;

        let appearance = match obj.get("appearance").and_then(Value::as_str) {
            Some(raw) if raw.trim().eq_ignore_ascii_case("light") => ThemeAppearance::Light,
            Some(raw) if raw.trim().eq_ignore_ascii_case("dark") => ThemeAppearance::Dark,
            Some(other) => {
                return Err(CoreError::InvalidThemeJson(format!(
                    "themes[{idx}].appearance has unsupported value \"{other}\""
                )));
            }
            None => match obj.get("style").and_then(Value::as_object) {
                Some(style) => style_color_visible(style, BACKGROUND_KEYS)?
                    .map_or(ThemeAppearance::Dark, appearance_for_background),
                None => ThemeAppearance::Dark,
            },
        };

        let mut tokens = match appearance {
            ThemeAppearance::Light => ShaleThemeTokens::shale_light(),
            ThemeAppearance::Dark => ShaleThemeTokens::shale_dark(),
        };

        tokens.name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{family_name} #{}", idx + 1));

        let style = obj.get("style").and_then(Value::as_object).ok_or_else(|| {
            CoreError::InvalidThemeJson(format!("themes[{idx}] is missing \"style\" object"))
        })?;

        if let Some(c) = style_color_visible(style, BACKGROUND_KEYS)? {
            tokens.background = c;
        }
        if let Some(c) = style_color_visible(
            style,
            &["surface.background", "panel.background", "background"],
        )? {
            tokens.surface = c;
        }
        if let Some(c) = style_color_visible(
            style,
            &[
                "elevated_surface.background",
                "surface.background",
                "panel.background",
                "background",
            ],
        )? {
            tokens.elevated_surface = c;
        }
        if let Some(c) = style_color_visible(style, &["border"])? {
            tokens.border = c;
        }
        if let Some(c) =
            style_color_visible(style, &["border.variant", "border.disabled", "border"])?
        {
            tokens.border_subtle = c;
        }
        if let Some(c) = style_color_visible(style, &["text"])? {
            tokens.text = c;
        }
        if let Some(c) = style_color_visible(style, &["text.muted", "text.placeholder"])? {
            tokens.text_muted = c;
        }
        if let Some(c) = style_color_visible(style, &["text.accent", "link_text.hover"])? {
            tokens.text_accent = c;
            tokens.accent = c;
            tokens.accent_foreground = contrasting_accent_foreground(c, tokens.background);
        }
        if let Some(c) =
            style_color_visible(style, &["element.selected", "ghost_element.selected"])?
        {
            tokens.selection = c;
        } else if let Some(c) = first_player_selection(style)? {
            tokens.selection = c;
        }
        if let Some(c) = style_color_visible(style, &["success", "created"])? {
            tokens.success = c;
        }
        if let Some(c) = style_color_visible(style, &["warning", "modified"])? {
            tokens.warning = c;
        }
        if let Some(c) = style_color_visible(style, &["error", "deleted"])? {
            tokens.error = c;
        }

        if let Some(syntax) = style.get("syntax").and_then(Value::as_object) {
            if let Some(c) = syntax_color(syntax, &["keyword"])? {
                tokens.syntax.keyword = c;
            }
            if let Some(c) = syntax_color(syntax, &["string", "string.escape"])? {
                tokens.syntax.string = c;
            }
            if let Some(c) = syntax_color(syntax, &["comment", "comment.doc"])? {
                tokens.syntax.comment = c;
            }
            if let Some(c) = syntax_color(syntax, &["function", "function.method"])? {
                tokens.syntax.function = c;
            }
            if let Some(c) = syntax_color(syntax, &["type", "constructor"])? {
                tokens.syntax.type_name = c;
            }
            if let Some(c) = syntax_color(syntax, &["number", "constant.numeric"])? {
                tokens.syntax.number = c;
            }
            if let Some(c) = syntax_color(syntax, &["operator"])? {
                tokens.syntax.operator = c;
            }
            if let Some(c) = syntax_color(syntax, &["constant", "boolean"])? {
                tokens.syntax.constant = c;
            }
            if let Some(c) = syntax_color(syntax, &["variable", "property"])? {
                tokens.syntax.variable = c;
            }
            if let Some(c) = syntax_color(
                syntax,
                &[
                    "punctuation",
                    "punctuation.bracket",
                    "punctuation.delimiter",
                ],
            )? {
                tokens.syntax.punctuation = c;
            }
        }

        let contrast = tokens.correct_imported_colors();
        result.push(ImportedZedTheme { tokens, contrast });
    }

    Ok(result)
}

/// Zed keys for the main background, most specific first.
const BACKGROUND_KEYS: &[&str] = &["editor.background", "background"];

/// Infers the appearance of a theme that does not declare one: light if dark text is the more
/// readable choice on its background.
fn appearance_for_background(background: RgbaColor) -> ThemeAppearance {
    let dark_text = background.contrast_ratio(RgbaColor::rgb(0x00, 0x00, 0x00));
    let light_text = background.contrast_ratio(RgbaColor::rgb(0xFF, 0xFF, 0xFF));
    if dark_text > light_text {
        ThemeAppearance::Light
    } else {
        ThemeAppearance::Dark
    }
}

/// Computes a WCAG-AA compliant (`>= 4.5:1`) foreground color for text rendered
/// over `accent`, compositing translucent accents over `background` first.
#[must_use]
pub fn contrasting_accent_foreground(accent: RgbaColor, background: RgbaColor) -> RgbaColor {
    const WCAG_AA_NORMAL_TEXT: f64 = 4.5;
    const LIGHT_INK: RgbaColor = RgbaColor::rgb(0xFF, 0xFF, 0xFF);
    const DARK_INK: RgbaColor = RgbaColor::rgb(0x0F, 0x10, 0x13);
    const PURE_BLACK: RgbaColor = RgbaColor::rgb(0x00, 0x00, 0x00);

    let effective_accent = accent.composite_over(background);
    let light_contrast = effective_accent.contrast_ratio(LIGHT_INK);
    let dark_contrast = effective_accent.contrast_ratio(DARK_INK);

    let (preferred, preferred_contrast) = if light_contrast >= dark_contrast {
        (LIGHT_INK, light_contrast)
    } else {
        (DARK_INK, dark_contrast)
    };

    if preferred_contrast >= WCAG_AA_NORMAL_TEXT {
        return preferred;
    }

    // In the narrow mid-luminance band (~0.183..0.198) where `#0f1013` and `#ffffff`
    // both dip slightly below 4.5:1, `#000000` is guaranteed to clear 4.5:1.
    let black_contrast = effective_accent.contrast_ratio(PURE_BLACK);
    if black_contrast > preferred_contrast {
        PURE_BLACK
    } else {
        preferred
    }
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing
/// commas before `}` or `]` while leaving string literals untouched.
fn strip_jsonc(input: &str) -> CoreResult<String> {
    let without_bom = input.strip_prefix('\u{feff}').unwrap_or(input);
    let without_comments = strip_jsonc_comments(without_bom)?;
    Ok(strip_trailing_commas(&without_comments))
}

fn strip_jsonc_comments(input: &str) -> CoreResult<String> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut copy_from = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < len {
            let next = bytes[i + 1];
            if next == b'/' {
                out.push_str(&input[copy_from..i]);
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                copy_from = i;
                continue;
            }
            if next == b'*' {
                out.push_str(&input[copy_from..i]);
                i += 2;
                let mut closed = false;
                let mut saw_newline = false;
                while i + 1 < len {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        out.push('\n');
                        saw_newline = true;
                    }
                    i += 1;
                }
                if !closed {
                    return Err(CoreError::InvalidThemeJson(
                        "unterminated /* block comment in theme JSON".into(),
                    ));
                }
                if !saw_newline {
                    out.push(' ');
                }
                copy_from = i;
                continue;
            }
        }

        i += 1;
    }

    out.push_str(&input[copy_from..]);
    Ok(out)
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut copy_from = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < len {
        let b = bytes[i];
        if in_string {
            if b == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }

        if b == b',' {
            let mut lookahead = i + 1;
            while lookahead < len && matches!(bytes[lookahead], b' ' | b'\t' | b'\r' | b'\n') {
                lookahead += 1;
            }
            if lookahead < len && matches!(bytes[lookahead], b'}' | b']') {
                out.push_str(&input[copy_from..i]);
                copy_from = i + 1;
            }
        }

        i += 1;
    }

    out.push_str(&input[copy_from..]);
    out
}

/// Parses a Zed theme color string, recognizing CSS `"transparent"` as `#00000000`.
fn parse_zed_color(raw: &str) -> CoreResult<RgbaColor> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("transparent") {
        return Ok(RgbaColor::rgba(0, 0, 0, 0));
    }
    RgbaColor::from_hex(trimmed)
}

/// Resolves the first visible (`a > 0`) color among `keys`.
///
/// Fully transparent colors (`#RRGGBB00` or `"transparent"`) and unparseable
/// earlier keys allow resolution to continue to later fallback keys. An
/// [`CoreError::InvalidColor`] is surfaced only when no fallback key yields a
/// valid color and at least one candidate failed to parse.
fn style_color_visible(
    style: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> CoreResult<Option<RgbaColor>> {
    let mut first_error: Option<CoreError> = None;
    for &key in keys {
        if let Some(val) = style.get(key)
            && let Some(raw) = val.as_str()
            && !raw.trim().is_empty()
        {
            match parse_zed_color(raw) {
                Ok(color) if color.a > 0 => return Ok(Some(color)),
                Ok(_) => {}
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(None)
}

fn syntax_color(
    syntax: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> CoreResult<Option<RgbaColor>> {
    let mut first_error: Option<CoreError> = None;
    for &key in keys {
        if let Some(entry) = syntax.get(key).and_then(Value::as_object)
            && let Some(raw) = entry.get("color").and_then(Value::as_str)
            && !raw.trim().is_empty()
        {
            match parse_zed_color(raw) {
                Ok(color) if color.a > 0 => return Ok(Some(color)),
                Ok(_) => {}
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(None)
}

fn first_player_selection(style: &serde_json::Map<String, Value>) -> CoreResult<Option<RgbaColor>> {
    let Some(players) = style.get("players").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut first_error: Option<CoreError> = None;
    for player in players {
        if let Some(obj) = player.as_object()
            && let Some(raw) = obj.get("selection").and_then(Value::as_str)
            && !raw.trim().is_empty()
        {
            match parse_zed_color(raw) {
                Ok(color) if color.a > 0 => return Ok(Some(color)),
                Ok(_) => {}
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(None)
}
