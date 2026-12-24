//! Text preparation for the conversation search index (`messages_fts`).
//!
//! FTS5's `unicode61` tokenizer only breaks at separators, so a sentence in a
//! script written without spaces between words (Chinese, Japanese, Thai, …)
//! becomes one long token, together with any Latin word written right next to
//! it. No query for a word inside the sentence can then match.
//!
//! [`separate_unspaced_scripts`] puts a space around every character of those
//! scripts, which makes each one its own token. The same function is applied to
//! indexed content (through the [`FTS_TEXT_SQL_FUNCTION`] SQL function called by
//! the `messages_fts` triggers) and to quoted query phrases, so searching `编程`
//! becomes the phrase `"编 程"`: an exact match on two adjacent characters at any
//! position. Unlike a `trigram` index this also serves one and two character
//! queries, which is the length of most Chinese and Japanese words.

use std::borrow::Cow;

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

/// Name of the SQL function used by the `messages_fts` triggers and migrations.
const FTS_TEXT_SQL_FUNCTION: &str = "shale_fts_text";

/// Setting that marks a pending re-index of rows written before schema version 9.
///
/// Holds the exclusive upper bound of the `messages.seq` values still to convert,
/// and is absent once nothing is left. Schema version 9 writes it.
pub(crate) const REINDEX_BEFORE_SETTING_KEY: &str = "search.unspaced_reindex_before";

/// Returns `true` for characters of scripts whose words are not delimited by
/// spaces, plus Hangul, where particles are attached to the word they follow.
///
/// Changing this set changes how text is indexed, so it needs a migration that
/// re-indexes `messages_fts`. It is separate from the knowledge base's `is_cjk`
/// for that reason: that set defines the stored lexical chunk vectors.
pub(crate) fn is_unspaced_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0E00..=0x0EFF        // Thai, Lao
            | 0x1000..=0x109F  // Myanmar
            | 0x1100..=0x11FF  // Hangul Jamo
            | 0x1780..=0x17FF  // Khmer
            | 0x3005..=0x3007  // Ideographic iteration mark, closing mark, zero
            | 0x3040..=0x30FF  // Hiragana, Katakana
            | 0x3100..=0x318F  // Bopomofo, Hangul Compatibility Jamo
            | 0x31A0..=0x31BF  // Bopomofo Extended
            | 0x31F0..=0x31FF  // Katakana Phonetic Extensions
            | 0x3400..=0x4DBF  // CJK Extension A
            | 0x4E00..=0x9FFF  // CJK Unified Ideographs
            | 0xA960..=0xA97F  // Hangul Jamo Extended-A
            | 0xAC00..=0xD7FF  // Hangul Syllables, Jamo Extended-B
            | 0xF900..=0xFAFF  // CJK Compatibility Ideographs
            | 0xFF66..=0xFFDC  // Halfwidth Katakana and Hangul
            | 0x1AFF0..=0x1B16F // Kana Extended and Supplement
            | 0x20000..=0x3FFFF // CJK Extensions B and later
    )
}

/// Inserts a space on each side of every [`is_unspaced_script`] character that
/// is not already next to whitespace. Other text is returned unchanged.
pub(crate) fn separate_unspaced_scripts(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.chars().any(is_unspaced_script) {
        return Cow::Borrowed(text);
    }
    // One extra byte per (usually three byte) character.
    let mut out = String::with_capacity(text.len() + text.len() / 3 + 1);
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if let Some(p) = prev
            && !p.is_whitespace()
            && !c.is_whitespace()
            && (is_unspaced_script(p) || is_unspaced_script(c))
        {
            out.push(' ');
        }
        out.push(c);
        prev = Some(c);
    }
    Cow::Owned(out)
}

/// Registers the SQL function that the `messages_fts` triggers call.
///
/// Every connection that migrates the schema or writes to `messages` needs it.
pub(crate) fn register_sql_function(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        FTS_TEXT_SQL_FUNCTION,
        1,
        // INNOCUOUS: pure, so it may run from triggers even if the connection
        // does not trust the schema.
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            // Lossy, so one damaged row can neither fail a migration nor a write.
            let text = String::from_utf8_lossy(ctx.get_raw(0).as_bytes()?);
            Ok(separate_unspaced_scripts(&text).into_owned())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::separate_unspaced_scripts;
    use std::borrow::Cow;

    #[test]
    fn separates_only_unspaced_scripts() {
        for unchanged in ["", "plain ASCII, a-b", "Füße naïve Привет مرحبا 🚀"] {
            assert!(matches!(
                separate_unspaced_scripts(unchanged),
                Cow::Borrowed(text) if text == unchanged
            ));
        }
        assert_eq!(
            separate_unspaced_scripts("我用Rust编程 ok"),
            "我 用 Rust 编 程 ok"
        );
        assert_eq!(separate_unspaced_scripts("ひカ한𠀀"), "ひ カ 한 𠀀");
    }

    #[test]
    fn separation_is_idempotent() {
        let once = separate_unspaced_scripts("日本語, the文章\nภาษาไทย").into_owned();
        assert_eq!(separate_unspaced_scripts(&once), once);
    }
}
