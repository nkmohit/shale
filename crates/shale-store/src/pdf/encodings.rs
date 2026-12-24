//! Simple-font encodings, Adobe glyph names, and clean-up of decoded characters.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::decode_winansi_byte;

/// Adobe Glyph List 2.0 (BSD-3-Clause, see the header of the file).
const GLYPH_LIST: &str = include_str!("glyphlist.txt");

/// Longest glyph name looked up. Real names are well under this.
const MAX_GLYPH_NAME_BYTES: usize = 128;

/// Mac OS Roman, `0x80..=0xFF`.
const MAC_ROMAN_HIGH: &str = "\
     ÄÅÇÉÑÖÜáàâäãåçéèêëíìîïñóòôöõúùûü\
     †°¢£§•¶ß®©™´¨≠ÆØ∞±≤≥¥µ∂∑∏π∫ªºΩæø\
     ¿¡¬√ƒ≈∆«»…\u{A0}ÀÃÕŒœ–—“”‘’÷◊ÿŸ⁄€‹›ﬁﬂ\
     ‡·‚„‰ÂÊÁËÈÍÎÏÌÓÔ\u{F8FF}ÒÚÛÙıˆ˜¯˘˙˚¸˝˛ˇ";

/// Adobe `StandardEncoding`, `0xA1..=0xFB`. `\0` marks an unassigned code.
const STANDARD_HIGH: &str = "\
    \u{A1}\u{A2}\u{A3}\u{2044}\u{A5}\u{192}\u{A7}\u{A4}'\u{201C}\u{AB}\u{2039}\u{203A}\u{FB01}\u{FB02}\
    \0\u{2013}\u{2020}\u{2021}\u{B7}\0\u{B6}\u{2022}\u{201A}\u{201E}\u{201D}\u{BB}\u{2026}\u{2030}\0\u{BF}\
    \0`\u{B4}\u{2C6}\u{2DC}\u{AF}\u{2D8}\u{2D9}\u{A8}\0\u{2DA}\u{B8}\0\u{2DD}\u{2DB}\u{2C7}\
    \u{2014}\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\
    \0\u{C6}\0\u{AA}\0\0\0\0\u{141}\u{D8}\u{152}\u{BA}\0\0\0\0\
    \0\u{E6}\0\0\0\u{131}\0\0\u{142}\u{F8}\u{153}\u{DF}";

/// Ordinary ideographs for the Kangxi radicals `U+2F00..=U+2FD5`.
const KANGXI_IDEOGRAPHS: &str = "\
     一丨丶丿乙亅二亠人儿入八冂冖冫几凵刀力勹匕匚匸十卜卩厂厶又口囗土士夂夊夕\
     大女子宀寸小尢尸屮山巛工己巾干幺广廴廾弋弓彐彡彳心戈戶手支攴文斗斤方无日\
     曰月木欠止歹殳毋比毛氏气水火爪父爻爿片牙牛犬玄玉瓜瓦甘生用田疋疒癶白皮皿\
     目矛矢石示禸禾穴立竹米糸缶网羊羽老而耒耳聿肉臣自至臼舌舛舟艮色艸虍虫血行\
     衣襾見角言谷豆豕豸貝赤走足身車辛辰辵邑酉釆里金長門阜隶隹雨靑非面革韋韭音\
     頁風飛食首香馬骨高髟鬥鬯鬲鬼魚鳥鹵鹿麥麻黃黍黑黹黽鼎鼓鼠鼻齊齒龍龜龠";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BaseEncoding {
    WinAnsi,
    MacRoman,
    Standard,
}

impl BaseEncoding {
    pub(super) fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"WinAnsiEncoding" => Some(Self::WinAnsi),
            b"MacRomanEncoding" => Some(Self::MacRoman),
            b"StandardEncoding" => Some(Self::Standard),
            _ => None,
        }
    }

    /// Characters for all 256 codes.
    pub(super) fn table(self) -> [Option<char>; 256] {
        let mut table = [None; 256];
        for (code, slot) in (0u8..=255).zip(table.iter_mut()) {
            *slot = match self {
                Self::WinAnsi => decode_winansi_byte(code),
                Self::MacRoman | Self::Standard => {
                    code.is_ascii().then(|| decode_winansi_byte(code)).flatten()
                }
            };
        }
        let (first, high) = match self {
            Self::WinAnsi => return table,
            Self::MacRoman => (0x80, MAC_ROMAN_HIGH),
            Self::Standard => {
                table[0x27] = Some('\u{2019}');
                table[0x60] = Some('\u{2018}');
                (0xA1, STANDARD_HIGH)
            }
        };
        for (slot, ch) in table[first..].iter_mut().zip(high.chars()) {
            *slot = (ch != '\0').then_some(ch);
        }
        table
    }
}

static GLYPHS: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    GLYPH_LIST
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.trim_end().split_once(';'))
        .collect()
});

/// Text for a glyph name, following the Adobe Glyph List specification:
/// listed names, `uniXXXX`, `uXXXXXX`, `_`-joined ligatures, `.variant` suffixes.
pub(super) fn glyph_name_text(name: &[u8]) -> Option<String> {
    if name.len() > MAX_GLYPH_NAME_BYTES {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?;
    let base = name.split('.').next().filter(|base| !base.is_empty())?;
    let mut text = String::new();
    for component in base.split('_') {
        if let Some(codes) = GLYPHS.get(component) {
            for code in codes.split(' ') {
                text.push(parse_code_point(code)?);
            }
        } else if let Some(digits) = component
            .strip_prefix("uni")
            .filter(|digits| !digits.is_empty() && digits.len().is_multiple_of(4))
        {
            for start in (0..digits.len()).step_by(4) {
                text.push(parse_code_point(digits.get(start..start + 4)?)?);
            }
        } else {
            let digits = component
                .strip_prefix('u')
                .filter(|digits| (4..=6).contains(&digits.len()))?;
            text.push(parse_code_point(digits)?);
        }
    }
    text.chars().all(usable_char).then_some(text)
}

fn parse_code_point(digits: &str) -> Option<char> {
    // `from_str_radix` alone would accept a leading `+`.
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    char::from_u32(u32::from_str_radix(digits, 16).ok()?)
}

/// Whether a mapped character is real text. Producers map glyphs they cannot
/// name to NUL, U+FFFD, or private-use code points.
pub(super) fn usable_char(ch: char) -> bool {
    match ch {
        '\t' | '\n' | '\r' | SYMBOL_BULLET | WINGDINGS_SQUARE => true,
        '\u{FFFD}' | '\u{E000}'..='\u{F8FF}' | '\u{F0000}'.. => false,
        _ => !ch.is_control(),
    }
}

/// Word list bullets, which arrive as the Symbol and Wingdings private-use codes.
const SYMBOL_BULLET: char = '\u{F0B7}';
const WINGDINGS_SQUARE: char = '\u{F0A7}';

/// Appends one decoded character in the form a person would type it.
///
/// Fonts often map a glyph to a ligature (`U+FB01`) or, in Chrome and macOS CJK
/// output, to a Kangxi radical (`U+2F47` for `U+65E5`). Those look the same but
/// never match a search for the ordinary spelling.
pub(super) fn push_font_char(ch: char, out: &mut String) {
    match ch {
        '\u{FB00}' => out.push_str("ff"),
        '\u{FB01}' => out.push_str("fi"),
        '\u{FB02}' => out.push_str("fl"),
        '\u{FB03}' => out.push_str("ffi"),
        '\u{FB04}' => out.push_str("ffl"),
        '\u{FB05}' | '\u{FB06}' => out.push_str("st"),
        '\u{A0}' | '\t' | '\n' | '\r' => out.push(' '),
        SYMBOL_BULLET => out.push('\u{2022}'),
        WINGDINGS_SQUARE => out.push('\u{25AA}'),
        '\u{2F00}'..='\u{2FD5}' => {
            // Every ideograph in the list takes three bytes.
            let start = (u32::from(ch) - 0x2F00) as usize * 3;
            let ideograph = KANGXI_IDEOGRAPHS.get(start..start + 3);
            out.push(ideograph.and_then(|s| s.chars().next()).unwrap_or(ch));
        }
        _ => out.push(ch),
    }
}

/// Scripts written without spaces between words.
pub(super) fn is_unspaced_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{2E80}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_encodings_differ_where_expected() {
        let win = BaseEncoding::WinAnsi.table();
        let mac = BaseEncoding::MacRoman.table();
        let standard = BaseEncoding::Standard.table();
        assert_eq!(win[0xE9], Some('\u{e9}'));
        assert_eq!(mac[0x8E], Some('\u{e9}'));
        assert_eq!(mac[0xD2], Some('\u{201C}'));
        assert_eq!(mac[0xFF], Some('\u{2C7}'));
        assert_eq!(standard[0x27], Some('\u{2019}'));
        assert_eq!(standard[0xAE], Some('\u{FB01}'));
        assert_eq!(standard[0xB0], None);
        assert_eq!(standard[0xC1], Some('`'));
        assert_eq!(standard[0xD0], Some('\u{2014}'));
        assert_eq!(standard[0xE1], Some('\u{C6}'));
        assert_eq!(standard[0xF5], Some('\u{131}'));
        assert_eq!(standard[0xFB], Some('\u{DF}'));
        assert_eq!(standard[0xFC], None);
        for table in [win, mac, standard] {
            assert_eq!(table[usize::from(b'Q')], Some('Q'));
        }
        assert_eq!(MAC_ROMAN_HIGH.chars().count(), 128);
        assert_eq!(KANGXI_IDEOGRAPHS.chars().count(), 214);
        assert!(KANGXI_IDEOGRAPHS.chars().all(|ch| ch.len_utf8() == 3));
    }

    #[test]
    fn glyph_names_follow_the_adobe_rules() {
        let text = |name: &str| glyph_name_text(name.as_bytes());
        assert_eq!(GLYPHS.len(), 4281);
        assert_eq!(text("eacute").as_deref(), Some("\u{e9}"));
        assert_eq!(text("a.sc").as_deref(), Some("a"));
        assert_eq!(text("f_i").as_deref(), Some("fi"));
        assert_eq!(text("uni65E5672C").as_deref(), Some("\u{65E5}\u{672C}"));
        assert_eq!(text("u1F680").as_deref(), Some("\u{1F680}"));
        for unknown in [
            ".notdef", "g12", "gid208", "uniD800", "uni+041", "u+0041", "uni65E", "",
        ] {
            assert_eq!(text(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn lookalike_characters_become_searchable() {
        let mut out = String::new();
        "of\u{FB01}ce \u{2F47}\u{672C} \u{F0B7} \u{2FD5}"
            .chars()
            .for_each(|ch| push_font_char(ch, &mut out));
        assert_eq!(out, "office \u{65E5}\u{672C} \u{2022} \u{9FA0}");
    }
}
