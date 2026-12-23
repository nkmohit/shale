//! Finds which parts of a message the search index matched.
//!
//! FTS5 `highlight()` knows this exactly, but it copies its whole output again for
//! every match, so on a long message with many matches it takes seconds. The search
//! query therefore only ranks messages, and [`MatchFinder`] runs `highlight()` on
//! pieces of a few KB in a small in-memory index with the same tokenizer. It stops at
//! the first piece with a match, which is all that a result row shows.

use std::cell::OnceCell;
use std::ops::Range;

use rusqlite::{Connection, OptionalExtension, params};
use shale_core::{SNIPPET_CLOSE, SNIPPET_OPEN};
use unicode_segmentation::GraphemeCursor;

use crate::error::StoreResult;
use crate::fts_text::{is_unspaced_script, separate_unspaced_scripts};

/// The tokenizer must be the one of `messages_fts`, or the matches differ.
const SCHEMA: &str = "
    CREATE VIRTUAL TABLE pieces USING fts5(content, tokenize = 'porter unicode61');
    CREATE VIRTUAL TABLE piece_terms USING fts5vocab(pieces, instance);";
/// Text on each side of the first match in which all matches are wanted. A snippet
/// never reaches further.
const CONTEXT_BYTES: usize = 1024;
/// Minimum size of the pieces that a long message is searched in.
const PIECE_BYTES: usize = 4 * CONTEXT_BYTES;
/// Maximum number of pieces of one message to try, first at likely places and then
/// from the start. This bounds the cost of a result, whatever the message length.
const MAX_PIECES: usize = 8;
/// Upper limit for the overlap of pieces, which otherwise grows with the query.
const MAX_OVERLAP_BYTES: usize = 16 * 1024;

/// Locates the matches of one query in the messages it found.
pub(crate) struct MatchFinder {
    index: Connection,
    /// Matches a piece that contains any of the query's terms.
    any_term: String,
    terms: Vec<String>,
    /// Pieces overlap by this much, so a phrase is whole in at least one of them.
    overlap: usize,
    /// How words that can match begin. Only long messages need it.
    word_starts: OnceCell<Vec<String>>,
}

impl MatchFinder {
    /// `terms` are the quoted FTS5 phrases of the query.
    pub(crate) fn new(terms: &[String]) -> StoreResult<Self> {
        let index = Connection::open_in_memory()?;
        index.execute_batch(SCHEMA)?;
        let longest_term = terms.iter().map(String::len).max().unwrap_or(0);
        // Tokenized like the messages. Spaces are only added inside the quotes.
        let terms: Vec<String> = terms
            .iter()
            .map(|term| separate_unspaced_scripts(term).into_owned())
            .collect();
        Ok(Self {
            index,
            any_term: terms.join(" OR "),
            terms,
            overlap: (longest_term * 2).clamp(CONTEXT_BYTES, MAX_OVERLAP_BYTES),
            word_starts: OnceCell::new(),
        })
    }

    /// Returns the sorted, separate byte ranges that match near the first match found
    /// in `content`, widened to whole characters as the user sees them.
    ///
    /// For a message of up to [`PIECE_BYTES`] these are all matches. The result is
    /// empty if a very long message has no match in the pieces that were tried.
    pub(crate) fn find(&self, content: &str) -> StoreResult<Vec<Range<usize>>> {
        let ranges = if content.len() <= PIECE_BYTES {
            self.matches_in(content, 0..content.len())?
        } else {
            self.find_in_long(content)?
        };
        Ok(widen_to_graphemes(content, ranges))
    }

    fn find_in_long(&self, content: &str) -> StoreResult<Vec<Range<usize>>> {
        let word_starts = self.word_starts()?;
        let likely = |from| find_word_start(content, from, word_starts);
        let next = |from| (from < content.len()).then_some(from);
        let mut ranges = self.first_matching_piece(content, likely)?;
        if ranges.is_empty() {
            // The likely places are a guess about stemming and accents.
            ranges = self.first_matching_piece(content, next)?;
        }
        Ok(ranges)
    }

    /// Tries pieces around the positions that `next_position` returns for the end of
    /// the text covered so far.
    fn first_matching_piece(
        &self,
        content: &str,
        next_position: impl Fn(usize) -> Option<usize>,
    ) -> StoreResult<Vec<Range<usize>>> {
        let piece_bytes = PIECE_BYTES.max(self.overlap * 4);
        let mut from = 0;
        for _ in 0..MAX_PIECES {
            let Some(position) = next_position(from) else {
                break;
            };
            let start = cut_before(content, position.saturating_sub(self.overlap));
            let end = cut_after(content, position + piece_bytes - self.overlap);
            let ranges = self.matches_in(content, start..end)?;
            if let Some(first) = ranges.first() {
                let context = cut_before(content, first.start.saturating_sub(CONTEXT_BYTES))
                    ..cut_after(content, first.end + CONTEXT_BYTES);
                if start <= context.start && context.end <= end {
                    return Ok(ranges);
                }
                return self.matches_in(content, context);
            }
            if end == content.len() {
                break;
            }
            from = content.floor_char_boundary(end - self.overlap);
        }
        Ok(Vec::new())
    }

    /// Returns the ranges of `content` that match inside `piece`.
    fn matches_in(&self, content: &str, piece: Range<usize>) -> StoreResult<Vec<Range<usize>>> {
        // `highlight()` drops text after a NUL. A space separates words just as well
        // and is as long, so positions stay the same.
        let text = content[piece.clone()].replace('\0', " ");
        // Rolled back on drop, so the index is empty again for the next piece.
        let tx = self.index.unchecked_transaction()?;
        tx.prepare_cached("INSERT INTO pieces(content) VALUES (?1)")?
            .execute(params![separate_unspaced_scripts(&text)])?;
        let ranges = tx
            .prepare_cached(
                "SELECT highlight(pieces, 0, ?2, ?3) FROM pieces WHERE pieces MATCH ?1",
            )?
            .query_row(
                params![
                    self.any_term,
                    SNIPPET_OPEN.to_string(),
                    SNIPPET_CLOSE.to_string()
                ],
                |row| Ok(highlighted_ranges(&text, row.get_ref(0)?.as_str()?)),
            )
            .optional()?
            .unwrap_or_default();
        Ok(ranges
            .into_iter()
            .map(|range| piece.start + range.start..piece.start + range.end)
            .collect())
    }

    /// Returns, for each term, how its longest word begins in every form that has the
    /// same stem.
    fn word_starts(&self) -> StoreResult<&[String]> {
        if let Some(starts) = self.word_starts.get() {
            return Ok(starts);
        }
        let mut starts = Vec::with_capacity(self.terms.len());
        for term in &self.terms {
            let tx = self.index.unchecked_transaction()?;
            tx.prepare_cached("INSERT INTO pieces(content) VALUES (?1)")?
                .execute(params![term])?;
            let stem: Option<String> = tx
                .prepare_cached("SELECT term FROM piece_terms ORDER BY length(term) DESC LIMIT 1")?
                .query_row([], |row| row.get(0))
                .optional()?;
            starts.extend(stem.map(|stem| common_word_start(&stem).to_owned()));
        }
        Ok(self.word_starts.get_or_init(|| starts))
    }
}

/// Returns the part of a Porter stem that every word with this stem begins with. The
/// stemmer only shortens words, except that it can end a stem in a letter which the
/// word does not have: `studies` is `studi`, but so is `study`, and `rating` is `rate`.
fn common_word_start(stem: &str) -> &str {
    let start = if stem.ends_with("bl") {
        // `sensibility` and `sensible` are `sensibl`.
        stem.strip_suffix('l')
    } else {
        stem.strip_suffix(['i', 'e'])
    };
    start.filter(|start| !start.is_empty()).unwrap_or(stem)
}

/// Returns the first position at or after `from` where a word begins with one of
/// `starts`. Outside ASCII a match can also begin inside a run of letters, because the
/// index splits words at vowel signs.
fn find_word_start(content: &str, from: usize, starts: &[String]) -> Option<usize> {
    let mut in_ascii_word = content[..from]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    for (offset, c) in content[from..].char_indices() {
        let is_ascii_word = c.is_ascii_alphanumeric();
        if (is_ascii_word || !c.is_ascii())
            && !(is_ascii_word && in_ascii_word)
            && starts
                .iter()
                .any(|start| begins_with(&content[from + offset..], start))
        {
            return Some(from + offset);
        }
        in_ascii_word = is_ascii_word;
    }
    None
}

/// Whether `text` begins with `folded`, a lowercase word without accents. Any accented
/// Latin letter is accepted for a plain one: a wrong guess only costs time.
fn begins_with(text: &str, folded: &str) -> bool {
    let mut letters = text.chars().filter(|c| !matches!(c, '\u{300}'..='\u{36f}'));
    folded.chars().all(|expected| {
        letters.next().is_some_and(|c| {
            c == expected
                || c.to_lowercase().next() == Some(expected)
                || (expected.is_ascii_alphabetic()
                    && matches!(c, '\u{c0}'..='\u{24f}' | '\u{1e00}'..='\u{1eff}'))
        })
    })
}

/// Whether the index never joins `c` with other characters into a word. Not complete: characters that
/// are missing here are only not used to cut the text.
fn is_separator(c: char) -> bool {
    c.is_whitespace()
        || is_unspaced_script(c)
        || (c.is_ascii() && !c.is_ascii_alphanumeric())
        || matches!(c, '\u{2010}'..='\u{2027}' | '\u{3001}'..='\u{3003}' | '\u{ff01}'..='\u{ff0f}')
}

/// Moves `position` back to the start of the word it is in, so that a piece does not
/// begin with a part of a word. In an unbroken run of over [`PIECE_BYTES`] it stays.
fn cut_before(content: &str, position: usize) -> usize {
    let position = content.floor_char_boundary(position);
    let limit = content.floor_char_boundary(position.saturating_sub(PIECE_BYTES));
    let word = content[limit..position]
        .trim_end_matches(|c| !is_separator(c))
        .len();
    if word == 0 && limit > 0 {
        position
    } else {
        limit + word
    }
}

/// Like [`cut_before`], but moves to the end of the word.
fn cut_after(content: &str, position: usize) -> usize {
    let position = content.ceil_char_boundary(position);
    let limit = content.ceil_char_boundary(position + PIECE_BYTES);
    match content[position..limit].find(is_separator) {
        Some(length) => position + length,
        None if limit == content.len() => limit,
        None => position,
    }
}

/// Widens each range to grapheme boundaries. The tokenizer ends a word before a
/// trailing vowel sign, as in Hindi or Thai, which must not be drawn on its own.
fn widen_to_graphemes(content: &str, ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    let is_boundary = |position| {
        // The whole text is given, so the cursor never asks for more of it.
        GraphemeCursor::new(position, content.len(), true)
            .is_boundary(content, 0)
            .unwrap_or(true)
    };
    let mut widened: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let mut start = range.start;
        while !is_boundary(start) {
            start = content.floor_char_boundary(start - 1);
        }
        let mut end = range.end;
        while !is_boundary(end) {
            end = content.ceil_char_boundary(end + 1);
        }
        match widened.last_mut() {
            Some(previous) if start < previous.end => previous.end = previous.end.max(end),
            _ => widened.push(start..end),
        }
    }
    widened
}

/// Returns the byte ranges of `content` that `highlighted` encloses in
/// [`SNIPPET_OPEN`] and [`SNIPPET_CLOSE`].
///
/// `highlighted` is the output of FTS5 `highlight()`, so these are the tokens the
/// index matched, with its own stemming, case and diacritics rules. Both strings
/// are walked together, and a character is only taken for a marker if it is not the
/// next one of `content`. Text that contains the marker characters itself
/// therefore cannot shift a range, and separators that only the indexed copy has
/// are skipped.
fn highlighted_ranges(content: &str, highlighted: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open: Option<usize> = None;
    let mut rest = content;
    for c in highlighted.chars() {
        let pos = content.len() - rest.len();
        if let Some(after) = rest.strip_prefix(c) {
            rest = after;
        } else if c == SNIPPET_OPEN {
            open = Some(pos);
        } else if c == SNIPPET_CLOSE
            && let Some(start) = open.take()
            && start < pos
        {
            ranges.push(start..pos);
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::quoted_terms;

    fn matched<'a>(content: &'a str, query: &str) -> Vec<&'a str> {
        let finder = MatchFinder::new(&quoted_terms(query)).unwrap();
        let ranges = finder.find(content).unwrap();
        ranges.into_iter().map(|range| &content[range]).collect()
    }

    #[test]
    fn long_text_is_matched_at_likely_places_and_then_from_the_start() {
        let filler = "nothing of interest here, ".repeat(40_000);
        for (word, query) in [
            ("studies", "study"),
            ("sensibility", "sensible"),
            ("rating", "rate"),
            ("Crème", "creme"),
            ("ДОМ", "дом"),
            ("भाषा", "भाषा"),
            ("编程", "编程"),
            ("ภาษา", "ภาษา"),
            ("quick\0brown fox", "\"the quick brown fox\""),
        ] {
            let word = word.replace("quick", "the quick");
            let content = format!("{filler}{word} {filler}");
            assert_eq!(matched(&content, query), [word.as_str()], "query {query:?}");
        }

        // `ratio` begins like `rate`, so the first likely places are wrong here.
        let content = format!("{}rates {filler}", "ratio ".repeat(2_000));
        assert_eq!(matched(&content, "rate"), ["rates"]);

        // Without any likely place, the text is read from its start.
        let content = format!("{}rates {filler}", "words ".repeat(2_000));
        let finder = MatchFinder::new(&quoted_terms("rate")).unwrap();
        let ranges = finder.first_matching_piece(&content, Some).unwrap();
        assert_eq!(&content[ranges[0].clone()], "rates");
    }

    #[test]
    fn every_match_around_the_first_one_is_found_wherever_pieces_are_cut() {
        for padding in PIECE_BYTES - 40..PIECE_BYTES + 40 {
            // One word without separators, so that cuts next to it are likely.
            let content = format!(
                "{} needle, needles {}",
                "x".repeat(padding),
                "y ".repeat(9_000)
            );
            assert_eq!(matched(&content, "needle"), ["needle", "needles"]);
            assert_eq!(matched(&content, "\"needle needles\""), ["needle, needles"]);
            let content = format!("{} needle, needles", "y ".repeat(padding));
            assert_eq!(matched(&content, "needle"), ["needle", "needles"]);
        }
    }

    #[test]
    fn pieces_never_begin_or_end_inside_a_word() {
        let content = "pineapple ".repeat(3_000);
        for position in PIECE_BYTES..PIECE_BYTES + 20 {
            assert!(content[cut_before(&content, position)..].starts_with("pineapple"));
            assert!(
                content[..cut_after(&content, position)]
                    .trim_end()
                    .ends_with("pineapple")
            );
        }
        // An unbroken run is cut anyway, so that no piece is larger than intended.
        let run = "д".repeat(30_000);
        let position = run.floor_char_boundary(30_000);
        assert_eq!(cut_before(&run, position), position);
        assert_eq!(cut_after(&run, position), position);
    }

    #[test]
    fn pieces_use_the_tokenizer_of_the_message_index() {
        let tokenizer = "tokenize = 'porter unicode61'";
        assert!(SCHEMA.contains(tokenizer));
        let store =
            crate::Store::open_in_memory(std::sync::Arc::new(crate::MemorySecretStore::new()))
                .unwrap();
        let sql: String = store
            .with_read_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT sql FROM sqlite_master WHERE name = 'messages_fts'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert!(sql.contains(tokenizer), "{sql}");
    }

    #[test]
    fn marker_characters_in_the_text_do_not_move_or_fake_a_highlight() {
        let content = format!("{SNIPPET_CLOSE} icon {SNIPPET_OPEN} then\n  match  end");
        let highlighted = content.replace("match", &format!("{SNIPPET_OPEN}match{SNIPPET_CLOSE}"));
        let ranges = highlighted_ranges(&content, &highlighted);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].clone()], "match");
    }

    #[test]
    fn highlight_ranges_skip_separators_added_for_the_index() {
        let highlighted = format!("我 用 {SNIPPET_OPEN}编 程{SNIPPET_CLOSE} 吧");
        let content = "我用编程吧";
        let ranges = highlighted_ranges(content, &highlighted);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&content[ranges[0].clone()], "编程");
    }
}
