//! Varied text for the latency gates: a large Zipf vocabulary, a mixed 10,000-message
//! thread, long streaming replies, and FTS5 query buckets.
//!
//! Everything here is deterministic. Only integer arithmetic, divisions and
//! multiplications are used, because `ln` and `powf` can differ between platforms.

use std::fmt::Write as _;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use chrono::{Duration, TimeZone, Utc};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, ConversationTree,
    Message, MessageId, MessageStatus, ProviderKind,
};

use crate::seed::{BASE_EPOCH_SECS, CodeLang, DeterministicRng, generate_fenced_code_block};

/// Number of distinct words in [`ZipfVocabulary::shared`].
pub const VOCABULARY_SIZE: usize = 50_000;

/// The most frequent words, in rank order. Real English function words come first, so that
/// questions such as "how do i" have the huge posting lists they have in real chats.
const FREQUENT_WORDS: &[&str] = &[
    "the", "to", "of", "and", "a", "in", "is", "i", "it", "that", "for", "you", "do", "with",
    "this", "on", "how", "be", "are", "not", "can", "what", "if", "when", "error", "from", "an",
    "or", "we", "my", "use", "function", "why", "data", "file", "value", "code", "server", "user",
    "query", "memory", "request", "table", "thread", "response", "string", "index", "buffer",
    "model", "test",
];

/// Consonants and vowels of the synthetic words. The letters `d`, `g` and `s` are left out, so
/// that the porter stemmer does not see "-ed", "-ing" or "-s" and merge different words.
const CONSONANTS: &[u8] = b"bcfhjklmnprtvwz";
const VOWELS: &[u8] = b"aeiou";
/// Distinct words of three consonant-vowel syllables (`75^3`).
const SYNTHETIC_WORD_COUNT: usize = 421_875;

/// Returns the synthetic word with this number. Different numbers give different words.
fn synthetic_word(number: usize) -> String {
    // A multiplier coprime to the count spreads neighbouring ranks over the alphabet.
    let mut code = (number * 98_317) % SYNTHETIC_WORD_COUNT;
    let mut word = String::with_capacity(6);
    for _ in 0..3 {
        let syllable = code % 75;
        code /= 75;
        word.push(char::from(CONSONANTS[syllable / VOWELS.len()]));
        word.push(char::from(VOWELS[syllable % VOWELS.len()]));
    }
    word
}

/// Words whose frequency falls with their rank as in natural language: rank `r` is drawn with
/// probability proportional to `1 / r`.
#[derive(Debug)]
pub struct ZipfVocabulary {
    words: Vec<String>,
    /// Sum of `1 / rank` up to and including each word.
    cumulative_weight: Vec<f64>,
}

impl ZipfVocabulary {
    fn new(size: usize) -> Self {
        let mut words: Vec<String> = FREQUENT_WORDS.iter().map(|&w| w.to_owned()).collect();
        words.extend((0..size.saturating_sub(words.len())).map(synthetic_word));
        let mut total = 0.0;
        let cumulative_weight = (1..=words.len())
            .map(|rank| {
                total += 1.0 / (rank as f64);
                total
            })
            .collect();
        Self {
            words,
            cumulative_weight,
        }
    }

    /// The vocabulary of [`VOCABULARY_SIZE`] words that all generators share.
    pub fn shared() -> &'static Self {
        static SHARED: LazyLock<ZipfVocabulary> =
            LazyLock::new(|| ZipfVocabulary::new(VOCABULARY_SIZE));
        &SHARED
    }

    /// Returns the word at a 0-based frequency rank.
    #[must_use]
    pub fn word(&self, rank: usize) -> &str {
        &self.words[rank.min(self.words.len() - 1)]
    }

    fn sample(&self, rng: &mut DeterministicRng) -> &str {
        let total = self.cumulative_weight.last().copied().unwrap_or(1.0);
        // 53 random bits fill the mantissa of an `f64` in `0.0..1.0`.
        let fraction = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        let rank = self
            .cumulative_weight
            .partition_point(|&weight| weight <= fraction * total);
        self.word(rank)
    }
}

/// Appends sentences of vocabulary words until `target_chars` more characters are written.
fn push_prose(out: &mut String, rng: &mut DeterministicRng, target_chars: usize) {
    let vocabulary = ZipfVocabulary::shared();
    let end = out.len() + target_chars;
    let mut sentences = 0usize;
    while out.len() < end {
        if sentences > 0 {
            // Four or five sentences form a paragraph.
            out.push_str(if sentences.is_multiple_of(5) {
                "\n\n"
            } else {
                " "
            });
        }
        for position in 0..rng.next_range(7, 16) {
            let word = vocabulary.sample(rng);
            if position == 0 {
                let (first, rest) = word.split_at(1);
                out.push_str(&first.to_ascii_uppercase());
                out.push_str(rest);
            } else {
                out.push(' ');
                out.push_str(word);
            }
        }
        out.push('.');
        sentences += 1;
    }
}

/// Generates about 300 characters of prose, the length of one fixed seed paragraph.
pub(crate) fn zipf_paragraph(rng: &mut DeterministicRng) -> String {
    let mut paragraph = String::with_capacity(360);
    push_prose(&mut paragraph, rng, 260);
    // One paragraph has no blank lines inside.
    paragraph.replace("\n\n", " ")
}

/// Sentences in scripts that the tokenizer and the store treat differently from ASCII.
pub(crate) const NON_ASCII_SENTENCES: &[&str] = &[
    "数据库连接池在高并发下会耗尽，需要设置超时。",
    "検索インデックスの更新が遅い場合は、トランザクションをまとめてください。",
    "Задержка хвостовых запросов растёт из-за блокировки журнала.",
    "Les données sont déjà chiffrées avant l'écriture sur le disque.",
    "메모리 누수를 찾으려면 할당 기록을 비교하세요.",
    "Η μνήμη ελευθερώνεται όταν κλείσει η σύνδεση.",
];

/// Returns the reference that only the messages of one seeded conversation contain.
///
/// The digits keep it outside the vocabulary, and the final `x` keeps the porter stemmer away.
pub(crate) fn rare_reference(conversation_index: usize) -> String {
    format!("inc{conversation_index:06}x")
}

/// Search queries that put the same kind of load on FTS5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fts5QueryBucket {
    pub name: &'static str,
    /// Fewest and most messages that each query may match, counted up to the search limit.
    pub expected_hits: (usize, usize),
    pub queries: Vec<String>,
}

const QUERIES_PER_BUCKET: usize = 40;

/// Builds the FTS5 query buckets for a corpus of `conversation_count` seeded conversations.
///
/// `limit` is the search limit, so common words must fill it.
#[must_use]
pub fn fts5_query_buckets(conversation_count: usize, limit: usize) -> Vec<Fts5QueryBucket> {
    let vocabulary = ZipfVocabulary::shared();

    let mut common: Vec<String> = [
        "the",
        "how do i",
        "the error",
        "what is the",
        "why is the query",
        "can you use this",
        "sqlite",
        "tokio",
        "gpui",
        "latency",
    ]
    .map(str::to_owned)
    .to_vec();
    // Every second rank, so that posting lists of different lengths take part.
    common.extend(
        (0..QUERIES_PER_BUCKET - common.len())
            .map(|step| vocabulary.word(20 + step * 2).to_owned()),
    );

    let selective = (0..QUERIES_PER_BUCKET)
        .map(|step| rare_reference(step * conversation_count / QUERIES_PER_BUCKET))
        .collect();

    // Words that are absent, typos, and frequent words together with an absent one.
    let mut no_hit: Vec<String> = [
        "qwxzyv",
        "kubernetes",
        "sqllite",
        "the qwxzyv",
        "how do i qwxzyv",
    ]
    .map(str::to_owned)
    .to_vec();
    no_hit.extend((0..QUERIES_PER_BUCKET - no_hit.len()).map(|step| {
        let absent = format!("absent{step:03}x");
        if step % 2 == 0 {
            absent
        } else {
            format!("{} {absent}", vocabulary.word(step))
        }
    }));

    let mut phrase_and_prefix: Vec<String> = [
        "\"frame windows\"",
        "\"write-ahead log\"",
        "\"sibling branches\"",
        "\"packet boundaries\"",
        "\"working set\"",
        "\"provider api credentials\"",
        "checkpoint*",
        "lineariz*",
        "coalesc*",
        "alloc*",
        "subproc*",
        "virtual*",
    ]
    .map(str::to_owned)
    .to_vec();
    // Two letters expand to thousands of words, three letters to some hundreds.
    phrase_and_prefix.extend(
        (0..QUERIES_PER_BUCKET - phrase_and_prefix.len()).map(|step| {
            let word = vocabulary.word(FREQUENT_WORDS.len() + step);
            format!("{}*", &word[..2 + step % 2])
        }),
    );

    let long = crate::seed::PROSE_PARAGRAPHS
        .iter()
        .flat_map(|paragraph| {
            let words: Vec<&str> = paragraph
                .split_whitespace()
                // Code marks and quotes would turn the pasted sentence into phrases.
                .filter(|word| {
                    word.chars()
                        .all(|c| c.is_alphanumeric() || ",.-".contains(c))
                })
                .collect();
            (0..7)
                .map(|start| {
                    words
                        .iter()
                        .skip(start * 2)
                        .take(12 + start % 3)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
        })
        .take(QUERIES_PER_BUCKET)
        .collect();

    let mut non_ascii: Vec<String> = NON_ASCII_SENTENCES
        .iter()
        .flat_map(|sentence| {
            if sentence.contains(' ') {
                sentence
                    .split(' ')
                    .map(|word| word.trim_end_matches(['.', ',']).to_owned())
                    .collect::<Vec<_>>()
            } else {
                // Text without spaces is searched by parts of a sentence.
                let chars: Vec<char> = sentence.chars().collect();
                chars
                    .windows(4)
                    .step_by(3)
                    .map(|part| part.iter().collect())
                    .collect()
            }
        })
        .filter(|query: &String| {
            !query.is_ascii() && query.chars().filter(|c| c.is_alphanumeric()).count() > 1
        })
        .collect();
    non_ascii.truncate(QUERIES_PER_BUCKET);

    vec![
        Fts5QueryBucket {
            name: "common words",
            expected_hits: (limit, limit),
            queries: common,
        },
        Fts5QueryBucket {
            name: "selective",
            expected_hits: (1, 9),
            queries: selective,
        },
        Fts5QueryBucket {
            name: "no hit",
            expected_hits: (0, 0),
            queries: no_hit,
        },
        Fts5QueryBucket {
            name: "phrase and prefix",
            expected_hits: (1, limit),
            queries: phrase_and_prefix,
        },
        Fts5QueryBucket {
            name: "long pasted text",
            expected_hits: (1, limit),
            queries: long,
        },
        Fts5QueryBucket {
            name: "non-ASCII",
            expected_hits: (1, limit),
            queries: non_ascii,
        },
    ]
}

/// Draws a reply length in characters. It is close to log-normal with a median of 400: 16 coin
/// flips each multiply or divide by 1.35, so 2 in 1,000 replies are longer than 10,000.
fn reply_length(rng: &mut DeterministicRng) -> usize {
    let mut length = 400.0_f64;
    for _ in 0..16 {
        if rng.chance_pct(50) {
            length *= 1.35;
        } else {
            length /= 1.35;
        }
    }
    (length as usize).max(12)
}

fn push_mixed_reply(out: &mut String, rng: &mut DeterministicRng, index: usize) {
    let length = reply_length(rng);
    push_prose(out, rng, length);
    match rng.next_usize(100) {
        0..=22 => {
            let language = CodeLang::ALL[rng.next_usize(CodeLang::ALL.len())];
            let lines = rng.next_range(15, 80);
            out.push_str("\n\n");
            out.push_str(&generate_fenced_code_block(
                language, lines, "bench", "sample", index,
            ));
        }
        23..=25 => {
            out.push_str("\n\n");
            push_long_code(out, rng, 150 + index % 250);
            out.push_str("```");
        }
        26..=35 => {
            out.push_str("\n\n| Stage | p50 | p95 | Bytes |\n| --- | ---: | ---: | ---: |");
            for row in 0..rng.next_range(4, 12) {
                let _ = write!(
                    out,
                    "\n| stage_{index}_{row} | {} | {} | {} |",
                    rng.next_usize(900),
                    rng.next_usize(9_000),
                    rng.next_usize(1 << 20)
                );
            }
        }
        36..=41 => {
            let _ = write!(
                out,
                "\n\n$$\n\\frac{{\\sum_{{i=1}}^{{{index}}} x_i^2}}{{\\sqrt{{n + {index}}}}} = \\int_0^1 f_{{{index}}}(t)\\,dt\n$$"
            );
        }
        42..=45 => {
            let _ = write!(
                out,
                "\n\n```mermaid\nflowchart TD\n    A[Request {index}] --> B{{Cached?}}\n    B -->|yes| C[Reply {index}]\n    B -->|no| D[Load {index}]\n    D --> C\n```"
            );
        }
        _ => {}
    }
}

/// Appends an open Rust fence with `lines` different lines of code.
fn push_long_code(out: &mut String, rng: &mut DeterministicRng, lines: usize) {
    out.push_str("```rust\n");
    for line in 0..lines {
        let _ = writeln!(
            out,
            "    let {}_{line} = {}({}, {:?});",
            ZipfVocabulary::shared().word(100 + line),
            synthetic_word(rng.next_usize(500)),
            rng.next_usize(10_000),
            ZipfVocabulary::shared().sample(rng)
        );
    }
}

/// Smallest valid PNG: one transparent pixel.
const PIXEL_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// Builds one thread of `count` messages with the variety of real chats: log-normal lengths,
/// about 5% of messages with an image, code of up to 400 lines, tables, LaTeX, Mermaid and
/// reasoning. No two messages have the same text.
pub fn generate_mixed_thread(seed: u64, count: usize) -> Result<ConversationTree> {
    let mut rng = DeterministicRng::new(seed ^ 0x5C20_11ED);
    let start = Utc
        .timestamp_opt(BASE_EPOCH_SECS, 0)
        .single()
        .context("invalid base epoch")?;
    let mut conversation = Conversation::new(format!("Mixed thread ({count} messages)"));
    conversation.id = ConversationId::from_uuid(rng.next_uuid());
    conversation.created_at = start;

    let mut messages: Vec<Message> = Vec::with_capacity(count);
    for index in 0..count {
        let parent = messages.last().map(|message| message.id);
        let mut text = String::new();
        let mut message = if index % 2 == 0 {
            let length = (reply_length(&mut rng) / 4).max(12);
            push_prose(&mut text, &mut rng, length);
            let mut message = Message::user(conversation.id, parent, text);
            // Every tenth prompt, so every twentieth message.
            if rng.chance_pct(10) {
                message.attachments.push(Attachment {
                    id: AttachmentId::from_uuid(rng.next_uuid()),
                    name: format!("screenshot_{index}.png"),
                    mime_type: "image/png".to_owned(),
                    kind: AttachmentKind::Image,
                    size_bytes: 70,
                    path: None,
                    data_base64: Some(PIXEL_PNG_BASE64.to_owned()),
                    blob_sha256: None,
                });
            }
            message
        } else {
            push_mixed_reply(&mut text, &mut rng, index);
            let mut message = Message::assistant(
                conversation.id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-5-5",
                text,
                MessageStatus::Complete,
            );
            if rng.chance_pct(15) {
                let mut reasoning = String::new();
                push_prose(&mut reasoning, &mut rng, 500);
                message.reasoning = Some(reasoning);
            }
            message
        };
        message.id = MessageId::from_uuid(rng.next_uuid());
        message.created_at = start + Duration::seconds(index as i64);
        messages.push(message);
    }
    conversation.active_leaf = messages.last().map(|message| message.id);
    ConversationTree::from_messages(conversation, messages)
        .context("mixed thread failed ConversationTree validation")
}

/// Builds the first `bytes` of a long reply that is inside an open Rust fence, as it is while a
/// model streams a large file. A quarter is prose and finished blocks before the fence.
#[must_use]
pub fn open_fence_reply(seed: u64, bytes: usize) -> String {
    let mut rng = DeterministicRng::new(seed ^ 0x0FE9_CE00);
    let mut reply = String::with_capacity(bytes + 128);
    while reply.len() < bytes / 4 {
        push_prose(&mut reply, &mut rng, 600);
        reply.push_str("\n\n");
        reply.push_str(&generate_fenced_code_block(
            CodeLang::Rust,
            20,
            "bench",
            "sample",
            reply.len(),
        ));
        reply.push_str("\n\n");
    }
    reply.push_str("```rust\n");
    let mut line = 0usize;
    while reply.len() < bytes {
        let _ = writeln!(
            reply,
            "    let field_{line} = parse_header({}, offset + {line});",
            rng.next_usize(10_000)
        );
        line += 1;
    }
    reply
}

/// Builds a composer draft of about `bytes` characters over several paragraphs.
#[must_use]
pub fn composer_draft(seed: u64, bytes: usize) -> String {
    let mut rng = DeterministicRng::new(seed ^ 0xD4AF_7000);
    let mut draft = String::with_capacity(bytes + 128);
    push_prose(&mut draft, &mut rng, bytes);
    draft
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::seed::DEFAULT_SEED;

    #[test]
    fn vocabulary_is_large_distinct_and_zipf_distributed() {
        let vocabulary = ZipfVocabulary::shared();
        let distinct: HashSet<&String> = vocabulary.words.iter().collect();
        assert_eq!(distinct.len(), VOCABULARY_SIZE);

        let mut rng = DeterministicRng::new(DEFAULT_SEED);
        let mut first = 0usize;
        let mut tenth = 0usize;
        let mut seen: HashSet<&str> = HashSet::new();
        for _ in 0..200_000 {
            let word = vocabulary.sample(&mut rng);
            first += usize::from(word == vocabulary.word(0));
            tenth += usize::from(word == vocabulary.word(9));
            seen.insert(word);
        }
        assert!(
            (7..=13).contains(&(first / tenth)),
            "rank 1 must be about ten times as frequent as rank 10: {first} and {tenth}"
        );
        assert!(seen.len() > 20_000, "only {} distinct words", seen.len());
    }

    #[test]
    fn mixed_thread_is_deterministic_and_covers_every_costly_renderer() {
        let tree = generate_mixed_thread(DEFAULT_SEED, 2_000).expect("mixed thread");
        let again = generate_mixed_thread(DEFAULT_SEED, 2_000).expect("mixed thread again");
        let messages = tree.current_active_path();
        assert_eq!(messages.len(), 2_000);
        for (left, right) in messages.iter().zip(again.current_active_path()) {
            assert_eq!(left.id, right.id);
            assert_eq!(left.content, right.content);
        }

        let texts: HashSet<&str> = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(texts.len() > 1_990, "only {} different texts", texts.len());

        let with_image = messages
            .iter()
            .filter(|m| !m.attachments.is_empty())
            .count();
        assert!((60..=140).contains(&with_image), "{with_image} images");
        for needle in ["$$", "```mermaid", "```rust", "| --- |"] {
            assert!(texts.iter().any(|text| text.contains(needle)), "{needle}");
        }
        assert!(messages.iter().any(|m| m.reasoning.is_some()));
        assert!(messages.iter().any(|m| m.content.lines().count() > 150));

        // Log-normal lengths have a mean well above the median.
        let mut lengths: Vec<usize> = (0..10_000)
            .scan(DeterministicRng::new(1), |rng, _| Some(reply_length(rng)))
            .collect();
        lengths.sort_unstable();
        assert!((250..=600).contains(&lengths[5_000]));
        assert!(lengths.iter().sum::<usize>() / 10_000 > lengths[5_000] * 3 / 2);
        assert!(lengths[9_999] > 10_000);
    }

    #[test]
    fn long_reply_ends_inside_an_open_rust_fence() {
        let reply = open_fence_reply(DEFAULT_SEED, 50_000);
        assert!((50_000..50_200).contains(&reply.len()));
        assert_eq!(reply.matches("```").count() % 2, 1);
        let (_, open) = reply.rsplit_once("```").expect("fence");
        assert!(open.starts_with("rust\n") && open.len() > 30_000);
    }

    #[test]
    fn query_buckets_are_full_and_do_not_repeat_queries() {
        let buckets = fts5_query_buckets(2_000, 50);
        assert_eq!(buckets.len(), 6);
        for bucket in &buckets {
            let distinct: HashSet<&String> = bucket.queries.iter().collect();
            assert_eq!(distinct.len(), bucket.queries.len(), "{}", bucket.name);
            assert!(bucket.queries.len() >= 25, "{}", bucket.name);
        }
    }
}
