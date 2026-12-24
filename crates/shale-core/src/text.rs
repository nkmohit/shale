//! Unicode-aware text helpers shared by title generation and name matching.

use icu_normalizer::ComposingNormalizerBorrowed;
use unicode_segmentation::UnicodeSegmentation as _;

/// Scalar values [`truncate_graphemes`] allows per grapheme cluster, averaged over the text.
/// The longest standard emoji sequences use about ten, but a base letter can carry any number
/// of combining marks, so without this bound a one-grapheme title could be arbitrarily large.
const MAX_SCALARS_PER_GRAPHEME: usize = 16;

/// Caps `text` at `max` user-perceived characters (extended grapheme clusters).
///
/// Text that fits is returned unchanged. Otherwise whole clusters are kept, trailing
/// whitespace is dropped, and `ellipsis` is appended, with the ellipsis counted inside
/// `max`. Emoji sequences, flags, and base letters with combining marks are never split.
/// Text with an extreme number of combining marks is cut earlier so its size stays bounded.
/// When `max` leaves no room for text next to the ellipsis, the text is cut without one.
#[must_use]
pub fn truncate_graphemes(text: &str, max: usize, ellipsis: &str) -> String {
    let ellipsis_len = grapheme_count(ellipsis);
    let (ellipsis, budget) = if max > ellipsis_len {
        (ellipsis, max - ellipsis_len)
    } else {
        ("", max)
    };
    let max_scalars = max.saturating_mul(MAX_SCALARS_PER_GRAPHEME);

    let mut scalars = 0usize;
    // Byte length of the longest prefix that still leaves room for the ellipsis.
    let mut truncated_end = 0usize;
    for (index, (start, cluster)) in text.grapheme_indices(true).enumerate() {
        scalars = scalars.saturating_add(cluster.chars().count());
        if index >= max || scalars > max_scalars {
            let head = text.get(..truncated_end).unwrap_or_default().trim_end();
            return format!("{head}{ellipsis}");
        }
        if index < budget {
            truncated_end = start + cluster.len();
        }
    }
    text.to_owned()
}

/// Counts user-perceived characters (extended grapheme clusters) in `text`.
#[must_use]
pub fn grapheme_count(text: &str) -> usize {
    text.graphemes(true).count()
}

/// Maps Greek final sigma (`'ς'`, U+03C2) to standard lowercase sigma (`'σ'`, U+03C3)
/// so `"ΟΔΟΣ"`, `"οδος"`, and `"οδοσ"` all match each other under per-character lowercasing.
#[inline]
#[must_use]
pub fn normalize_lowercase_char(c: char) -> char {
    if c == 'ς' { 'σ' } else { c }
}

/// Folds `text` into a key for case-insensitive substring matching of names and paths.
///
/// Applies full Unicode lowercasing (with [`normalize_lowercase_char`]) and then NFC, so
/// decomposed file names (`e` + U+0301) match the precomposed text that keyboards produce.
/// Fold both the needle and the candidate. The result is a key, not text to display.
#[must_use]
pub fn fold_for_match(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let lowercase = text
        .chars()
        .flat_map(char::to_lowercase)
        .map(normalize_lowercase_char);
    ComposingNormalizerBorrowed::new_nfc()
        .normalize_iter(lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAMILY: &str = "👨\u{200d}👩\u{200d}👧\u{200d}👦";

    #[test]
    fn truncation_keeps_whole_clusters_and_counts_the_ellipsis() {
        assert_eq!(
            truncate_graphemes(&FAMILY.repeat(12), 5, "…"),
            format!("{}…", FAMILY.repeat(4))
        );
        assert_eq!(
            truncate_graphemes(&"🇯🇵".repeat(40), 52, "…"),
            "🇯🇵".repeat(40)
        );
        assert_eq!(
            truncate_graphemes(&"🇯🇵".repeat(40), 8, "…"),
            format!("{}…", "🇯🇵".repeat(7))
        );
        assert_eq!(
            truncate_graphemes(&"e\u{301}".repeat(80), 52, "…"),
            format!("{}…", "e\u{301}".repeat(51))
        );
        assert_eq!(
            truncate_graphemes(&"👍🏽".repeat(9), 3, "..."),
            "👍🏽".repeat(3)
        );
    }

    #[test]
    fn truncation_boundaries_and_whitespace() {
        assert_eq!(truncate_graphemes("", 4, "…"), "");
        assert_eq!(truncate_graphemes("abcd", 4, "…"), "abcd");
        assert_eq!(truncate_graphemes("abcde", 4, "…"), "abc…");
        assert_eq!(truncate_graphemes("ab cde", 4, "…"), "ab…");
        assert_eq!(truncate_graphemes("abc", 1, "…"), "a");
        assert_eq!(truncate_graphemes("abc", 0, "…"), "");
    }

    #[test]
    fn truncation_bounds_stacked_combining_marks() {
        let stacked = format!("ok a{}", "\u{301}".repeat(100_000));
        assert_eq!(truncate_graphemes(&stacked, 52, "…"), "ok…");
    }

    #[test]
    fn fold_ignores_case_and_normalization_form() {
        assert_eq!(fold_for_match("README.md"), "readme.md");
        assert_eq!(
            fold_for_match("Résumé"),
            fold_for_match("RE\u{301}SUME\u{301}")
        );
        assert_eq!(fold_for_match("cafe\u{301}.md"), "café.md");
        assert_eq!(fold_for_match("Über"), "über");
        assert_eq!(fold_for_match("ΟΔΟΣ"), fold_for_match("οδος"));
        assert_eq!(fold_for_match("ДОКУМЕНТ"), "документ");
        assert_eq!(fold_for_match("İ"), fold_for_match("I\u{307}"));
    }
}
