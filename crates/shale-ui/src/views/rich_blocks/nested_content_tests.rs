//! Checks what a message shows against its source for many mixes of lists, quotes, code blocks
//! and formulas, complete and at every step of a stream.

use markdown::mdast::Node;
use markdown::{Constructs, ParseOptions, to_mdast};

use crate::views::thread::find_view_markdown;

use shale_core::markdown::{ListTextDedenter, RichBlock};

use super::cache::render_inline_math_block;
use super::{RichPart, analyze_rich_blocks, rich_message_parts, split_message_blocks};

/// How a piece of the source has to look on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Prose,
    Code,
    /// A formula on its own lines: a card, or Unicode text inside a quote.
    Formula,
    /// A formula within a line of prose.
    InlineFormula,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Prose,
    Code,
    ClosedCard,
    OpenCard,
}

/// Lines of one kind of content. `#` stands for a word that is unique in the message, and a
/// line that starts with `<` is written without the indentation of its list item.
struct Content {
    name: &'static str,
    lines: &'static [&'static str],
    styles: &'static [Style],
}

const CONTENTS: &[Content] = &[
    Content {
        name: "text",
        lines: &["#", "#"],
        styles: &[Style::Prose, Style::Prose],
    },
    Content {
        name: "code",
        lines: &["```text", "#", "    #", "```"],
        styles: &[Style::Code, Style::Code],
    },
    Content {
        name: "one-line formula",
        lines: &["$$#$$"],
        styles: &[Style::Formula],
    },
    Content {
        name: "formula on several lines",
        lines: &["$$", "#", "$$"],
        styles: &[Style::Formula],
    },
    Content {
        name: "bracket formula",
        lines: &[r"\[", "#", r"\]"],
        styles: &[Style::Formula],
    },
    Content {
        name: "two formulas on a line",
        lines: &["$$#$$ or# $$#$$"],
        styles: &[Style::InlineFormula, Style::Prose, Style::InlineFormula],
    },
    Content {
        name: "two bracket formulas on a line",
        lines: &[r"\[x_1 = #\] or# \[x_2 = #\]"],
        styles: &[Style::InlineFormula, Style::Prose, Style::InlineFormula],
    },
    Content {
        name: "formula line with too little indentation",
        lines: &["$$", "<#", "$$"],
        styles: &[Style::Formula],
    },
    Content {
        name: "inline formula",
        lines: &["# $#$ #"],
        styles: &[Style::Prose, Style::InlineFormula, Style::Prose],
    },
];

/// First line of the container, the prefix of its other lines, and a line after it.
const CONTAINERS: &[(&str, &str, &str)] = &[
    ("#", "", "#"),
    ("- #", "  ", "- #"),
    ("10. #", "    ", "11. #"),
    ("- #\n    - #", "      ", "    - #"),
    ("- #\n    - #", "      ", "- #"),
    ("1. #\n   - #", "     ", "2. #"),
    ("- #\n  - #\n    - #", "      ", "  - #"),
    ("> #", "> ", "\n#"),
    ("> - #", ">   ", "> - #"),
    ("- #\n  > #", "  > ", "- #"),
    ("- #\n    > #", "    > ", "- #"),
];

struct Sample {
    name: String,
    source: String,
    /// Every word of the source, in order, with its style.
    words: Vec<(String, Style)>,
}

impl Sample {
    fn push(&mut self, template: &str, styles: &mut impl Iterator<Item = Style>) {
        for (idx, piece) in template.split('#').enumerate() {
            if idx > 0 {
                let number = self.words.len();
                let letter = |n: usize| char::from(b'a' + u8::try_from(n % 26).unwrap());
                let word = format!("q{}{}z", letter(number / 26), letter(number));
                self.source.push_str(&word);
                self.words.push((word, styles.next().unwrap()));
            }
            self.source.push_str(piece);
        }
    }

    fn new(container: (&str, &str, &str), contents: [&Content; 2], separator: &str) -> Self {
        let (first, prefix, after) = container;
        let mut sample = Self {
            name: format!(
                "{} then {} in {first:?}, separated by {separator:?}",
                contents[0].name, contents[1].name
            ),
            source: String::new(),
            words: Vec::new(),
        };
        let prose = || std::iter::repeat(Style::Prose);
        sample.push(first, &mut prose());
        for content in contents {
            let mut styles = content.styles.iter().copied();
            // A blank line inside a quote still carries the marker of the quote.
            sample.source.push('\n');
            if !separator.is_empty() {
                sample.source.push_str(prefix.trim_end());
                sample.source.push('\n');
            }
            for (idx, line) in content.lines.iter().enumerate() {
                if idx > 0 {
                    sample.source.push('\n');
                }
                if let Some(line) = line.strip_prefix('<') {
                    sample.push(line, &mut styles);
                } else {
                    sample.source.push_str(prefix);
                    sample.push(line, &mut styles);
                }
            }
        }
        sample.push("\n", &mut prose());
        sample.push(after, &mut prose());
        sample.push("\n\n#\n", &mut prose());
        sample
    }

    fn all() -> Vec<Self> {
        let mut samples = Vec::new();
        for container in CONTAINERS {
            for first in CONTENTS {
                for second in CONTENTS {
                    // A quote needs its marker on every line of a formula.
                    let is_quote = container.1.contains('>');
                    if is_quote && [first, second].iter().any(|c| c.lines.contains(&"<#")) {
                        continue;
                    }
                    for separator in ["", "blank"] {
                        samples.push(Self::new(*container, [first, second], separator));
                    }
                }
            }
        }
        samples
    }
}

/// Texts that [`render_rich_message_body`] shows for `content`, in order.
pub(super) fn message_parts(content: &str, is_streaming: bool) -> Vec<RichPart> {
    let blocks = split_message_blocks(content, is_streaming);
    let (_, _, rendered) = analyze_rich_blocks(content, &blocks, render_inline_math_block);
    rich_message_parts(content, blocks, rendered)
}

/// Collects the visible texts of `markdown` as `TextView` parses them.
fn push_shown_markdown(markdown: &str, out: &mut Vec<(String, Shown)>) {
    fn visit(node: &Node, out: &mut Vec<(String, Shown)>) {
        match node {
            Node::Text(text) => out.push((text.value.clone(), Shown::Prose)),
            Node::Html(html) => out.push((html.value.clone(), Shown::Prose)),
            Node::InlineMath(math) => out.push((format!("${}$", math.value), Shown::Prose)),
            // `TextView` shows a math fence as a code block, without the text after the opener.
            Node::Math(math) => out.push((math.value.clone(), Shown::Code)),
            Node::Code(code) => out.push((code.value.clone(), Shown::Code)),
            Node::InlineCode(code) => out.push((code.value.clone(), Shown::Code)),
            _ => {}
        }
        for child in node.children().into_iter().flatten() {
            visit(child, out);
        }
    }
    let options = ParseOptions {
        constructs: Constructs {
            math_flow: true,
            math_text: true,
            ..Constructs::gfm()
        },
        ..ParseOptions::gfm()
    };
    visit(&to_mdast(markdown, &options).expect("valid Markdown"), out);
}

fn push_shown_card(card: &RichBlock, out: &mut Vec<(String, Shown)>) {
    if let RichBlock::MathDisplay { source, closed, .. } = card {
        let shown = if *closed {
            Shown::ClosedCard
        } else {
            Shown::OpenCard
        };
        out.push((source.clone(), shown));
    }
}

fn shown_in_message(content: &str, is_streaming: bool) -> Vec<(String, Shown)> {
    let mut out = Vec::new();
    for part in message_parts(content, is_streaming) {
        match part {
            RichPart::Markdown(text) => push_shown_markdown(&text, &mut out),
            RichPart::Card(_, card) => push_shown_card(&card, &mut out),
        }
    }
    out
}

/// What the in-chat find view shows for the blocks without a match.
fn shown_in_find(content: &str, is_streaming: bool) -> Vec<(String, Shown)> {
    let mut out = Vec::new();
    let mut dedenter = ListTextDedenter::for_single_blocks();
    for block in split_message_blocks(content, is_streaming) {
        let markdown = dedenter.dedent(content, &block, block.as_str(content));
        if let RichBlock::Markdown(block) = &block {
            push_shown_markdown(&find_view_markdown(block, &markdown), &mut out);
        } else {
            push_shown_card(&block, &mut out);
        }
    }
    out
}

/// Finds each word in the shown texts and checks that all words are there once, in order.
/// Returns the text and style around each word.
fn locate_words<'a>(
    words: &[&str],
    shown: &'a [(String, Shown)],
) -> Result<Vec<&'a (String, Shown)>, String> {
    let mut found = Vec::new();
    for entry in shown {
        for (start, _) in entry.0.match_indices('q') {
            if let Some(word) = entry.0.get(start..start + 4) {
                // Words that have only partly arrived are not complete yet.
                if word.ends_with('z') {
                    found.push((word, entry));
                }
            }
        }
    }
    let order: Vec<&str> = found.iter().map(|(word, _)| *word).collect();
    if order == words {
        Ok(found.into_iter().map(|(_, entry)| entry).collect())
    } else {
        Err(format!("source has {words:?}, but shown are {order:?}"))
    }
}

fn check_complete(sample: &Sample, shown: &[(String, Shown)]) -> Result<(), String> {
    let words: Vec<&str> = sample.words.iter().map(|(word, _)| word.as_str()).collect();
    let is_quote = sample.source.contains('>');
    for ((word, style), (text, seen)) in sample.words.iter().zip(locate_words(&words, shown)?) {
        let is_right = match style {
            Style::Prose | Style::InlineFormula => *seen == Shown::Prose,
            Style::Code => *seen == Shown::Code,
            Style::Formula if is_quote => *seen == Shown::Prose,
            Style::Formula => *seen == Shown::ClosedCard && text == word,
        };
        if !is_right {
            return Err(format!(
                "{word} is {style:?}, but shown as {seen:?} {text:?}"
            ));
        }
    }
    Ok(())
}

fn assert_no_failures(checked: usize, failures: &[String]) {
    assert!(checked > 1000, "only {checked} checks ran");
    assert!(
        failures.is_empty(),
        "{} of {checked} failed, the first ones:\n{}",
        failures.len(),
        failures[..failures.len().min(12)].join("\n\n")
    );
}

#[test]
fn mixed_content_shows_every_word_once_and_in_its_style() {
    let samples = Sample::all();
    let mut failures = Vec::new();
    for sample in &samples {
        let shown = shown_in_message(&sample.source, false);
        let mut result = check_complete(sample, &shown);
        // Delimiters, fences and quote markers are syntax and must not be visible.
        let stray = shown.iter().find(|(text, seen)| {
            *seen != Shown::Code
                && ["$", "\\", "[", "]", "`", ">"]
                    .iter()
                    .any(|s| text.contains(s))
        });
        if let (Ok(()), Some(stray)) = (&result, stray) {
            result = Err(format!("stray syntax in {stray:?}"));
        }
        if let Err(error) = result {
            failures.push(format!("{}: {error}\n{:?}", sample.name, sample.source));
        }
    }
    assert_no_failures(samples.len(), &failures);
}

#[test]
fn mixed_content_keeps_its_style_in_the_find_view() {
    let samples = Sample::all();
    let mut failures = Vec::new();
    for sample in &samples {
        if let Err(error) = check_complete(sample, &shown_in_find(&sample.source, false)) {
            failures.push(format!("{}: {error}\n{:?}", sample.name, sample.source));
        }
    }
    assert_no_failures(samples.len(), &failures);
}

#[test]
fn mixed_content_loses_nothing_while_streaming() {
    let mut checked = 0usize;
    let mut failures = Vec::new();
    // Different piece sizes, so that the stream stops at different places of similar samples.
    for (idx, sample) in Sample::all().iter().enumerate() {
        let mut frozen = 0usize;
        for end in (1..sample.source.len()).skip(idx % 11).step_by(11) {
            checked += 1;
            let source = &sample.source[..end];
            let arrived = sample
                .words
                .iter()
                .take_while(|(word, _)| source.contains(word.as_str()));
            let words: Vec<&str> = arrived.clone().map(|(word, _)| word.as_str()).collect();
            let shown = shown_in_message(source, true);
            let mut result = locate_words(&words, &shown).and_then(|found| {
                for ((word, style), (text, seen)) in arrived.zip(found) {
                    let is_right = match style {
                        Style::Code => *seen == Shown::Code,
                        Style::Prose => *seen == Shown::Prose,
                        Style::Formula | Style::InlineFormula => *seen != Shown::Code,
                    };
                    if !is_right {
                        return Err(format!(
                            "{word} is {style:?}, but shown in {seen:?} {text:?}"
                        ));
                    }
                }
                Ok(())
            });
            let (now_frozen, _) = shale_core::markdown::split_rich_frozen_and_tail(source);
            if now_frozen < frozen {
                result = Err(format!(
                    "frozen text went back from {frozen} to {now_frozen}"
                ));
            }
            frozen = now_frozen;
            if let Err(error) = result {
                failures.push(format!("{}: {error}\n{source:?}", sample.name));
                break;
            }
        }
    }
    assert_no_failures(checked, &failures);
}

/// Messages whose `$$` and `\[` are prose, or belong to a formula that is not a block. All of them
/// are text in the end.
const TEXT_DELIMITERS: &[&str] = &[
    // The formula starts on the marker line and its end is indented less than the item text.
    "- #\n    - $$\n    #\n    $$\n    - #\n    - #\n\n#.",
    "- #\n    - # $$\n    #\n    $$\n    - #\n    - #\n\n#.",
    "- #\n\n    - $$\n    #\n    $$\n\n      #\n\n    - #\n\n#.",
    "- $$\n#\n$$\n- #\n\n#.",
    // Prose.
    "1. #\n\n    \\[#] # #\n\n2. #",
    "1. #\n\n    \\[#] # #",
    "- #\n    - #:\n      $$ # #, $! # #\n    - #",
    "- #\n    - #:\n      $$ # #\n    - #\n      $$ # #\n",
    "- #\n  $$ # #, $! # #\n- #\n\n#",
    "- #\n    $$ # #\n    - #\n    - #\n",
    "- $$ # #\n- $$ # #\n- #\n",
    // Text on the line of a delimiter that is left over.
    "- # $$\n  #\n  $$ # #\n- #",
    "- #\n    $$ # #\n#\n\n#",
    "1. #\n\n    - $$# #",
    "1. #\n\n    - $$# #\n\n#",
    "- > $$# #",
    "- > $$# #\n\n#",
    // The item ends before the formula does.
    "- #\n    $$\n    # #\n- #\n\n#",
    "- #\n  $$\n  # #\n\n#\n\n  $$\n\n#",
    "- #\n    \\[\n    # #\n\n    # #\n\n#",
];

fn text_delimiter_samples() -> impl Iterator<Item = Sample> {
    TEXT_DELIMITERS.iter().map(|template| {
        let mut sample = Sample {
            name: "text with delimiters".to_owned(),
            source: String::new(),
            words: Vec::new(),
        };
        sample.push(template, &mut std::iter::repeat(Style::Prose));
        sample
    })
}

#[test]
fn delimiters_without_a_block_stay_text() {
    for sample in text_delimiter_samples() {
        for shown in [
            shown_in_message(&sample.source, false),
            shown_in_find(&sample.source, false),
        ] {
            if let Err(error) = check_complete(&sample, &shown) {
                panic!("{error}\n{:?}\n{shown:?}", sample.source);
            }
        }
    }
}

#[test]
fn delimiters_without_a_block_hide_nothing_while_streaming() {
    for sample in text_delimiter_samples() {
        for end in 1..=sample.source.len() {
            let source = &sample.source[..end];
            let words: Vec<&str> = sample
                .words
                .iter()
                .map(|(word, _)| word.as_str())
                .take_while(|word| source.contains(word))
                .collect();
            // The message can also stop here.
            for is_streaming in [true, false] {
                for shown in [
                    shown_in_message(source, is_streaming),
                    shown_in_find(source, is_streaming),
                ] {
                    let is_right = locate_words(&words, &shown)
                        .is_ok_and(|found| found.iter().all(|(_, seen)| *seen != Shown::Code));
                    assert!(is_right, "{words:?} in {source:?}, but shown is {shown:?}");
                }
            }
        }
    }
}
