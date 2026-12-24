//! Decides which code blocks without a file name are versions of the same artifact.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};

/// Share of lines, in percent, that an unnamed block must have in common with the latest
/// revision of an unnamed artifact to become its next revision.
///
/// Boilerplate such as imports is normally a smaller share of a block. A block that falls
/// short starts a new artifact, because a missing link between two versions is easier to
/// live with than a diff between unrelated programs. A block that only grew or shrank is a
/// revision too, although its share of common lines can be small.
pub const MIN_REVISION_SIMILARITY_PERCENT: usize = 70;

/// Share of the lines of the shorter block, in percent, that the longer one must contain for
/// the two to be revisions of each other at any length.
const MIN_CONTAINED_LINES_PERCENT: usize = 90;

/// Shortest block that can be recognized as a part of a longer one.
const MIN_CONTAINED_LINES: usize = 8;

/// Fewest common lines or words that count as similarity, unless the two texts are equal.
const MIN_COMMON_REVISION_PARTS: usize = 3;

/// Blocks with fewer lines are compared by words. One edited line is a large share of a small
/// diagram, and all of an SVG that is written on one line.
const MIN_LINES_TO_COMPARE_LINES: usize = 6;

/// Unnamed artifacts of the same language that a block is compared with, newest first. The
/// artifact list is rebuilt while the pane renders, so the work per block must be bounded.
pub(super) const MAX_REVISION_CANDIDATES: usize = 16;

/// Unnamed artifact that later blocks can join.
pub(super) struct UnnamedHistory {
    pub(super) history_idx: usize,
    pub(super) bucket: String,
    /// Lines of the latest revision.
    pub(super) lines: LineFingerprint,
}

pub(super) struct UnnamedBlock {
    pub(super) block_index: usize,
    pub(super) bucket: String,
    pub(super) lines: LineFingerprint,
}

/// Assigns the unnamed blocks of one reply to earlier unnamed artifacts, most similar pair
/// first. Returns a map from block index to position in `histories`.
///
/// The position of a block in its reply plays no part, so a block that a reply inserts before
/// an edited one does not take its place. An artifact gets at most one block of a reply: two
/// similar blocks in one reply are two snippets, not two versions.
pub(super) fn match_unnamed_blocks(
    blocks: &[UnnamedBlock],
    histories: &[UnnamedHistory],
) -> HashMap<usize, usize> {
    let mut pairs: Vec<(usize, usize, usize)> = Vec::new();
    for block in blocks {
        let candidates = histories
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, history)| history.bucket == block.bucket)
            .take(MAX_REVISION_CANDIDATES);
        for (slot, history) in candidates {
            if let Some(similarity) = history.lines.revision_similarity(&block.lines) {
                pairs.push((similarity, slot, block.block_index));
            }
        }
    }
    // Ties go to the newest artifact, then to the first block.
    pairs.sort_unstable_by_key(|&(similarity, slot, block_index)| {
        (
            std::cmp::Reverse(similarity),
            std::cmp::Reverse(slot),
            block_index,
        )
    });

    let mut matches: HashMap<usize, usize> = HashMap::new();
    let mut taken: HashSet<usize> = HashSet::new();
    for (_, slot, block_index) in pairs {
        if !matches.contains_key(&block_index) && taken.insert(slot) {
            matches.insert(block_index, slot);
        }
    }
    matches
}

/// Sorted hashes of the lines and words of a block, for a comparison in linear time.
///
/// Indentation and lines without a letter or digit (`}`, `---`) are left out, because they say
/// nothing about what a block contains.
pub(super) struct LineFingerprint {
    text: u64,
    pub(super) lines: Vec<u64>,
    words: Vec<u64>,
}

impl LineFingerprint {
    pub(super) fn new(content: &str) -> Self {
        let mut lines: Vec<u64> = content
            .lines()
            .map(str::trim)
            .filter(|line| line.chars().any(char::is_alphanumeric))
            .map(hash_text)
            .collect();
        lines.sort_unstable();
        let mut words: Vec<u64> = without_svg_root_tag(content)
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(hash_text)
            .collect();
        words.sort_unstable();
        Self {
            text: hash_text(content.trim()),
            lines,
            words,
        }
    }

    /// Returns the share of common lines, or of common words for small blocks, in per mille if
    /// `other` is similar enough to be a revision of `self`.
    pub(super) fn revision_similarity(&self, other: &Self) -> Option<usize> {
        if self.text == other.text {
            return Some(1000);
        }
        let shorter = self.lines.len().min(other.lines.len());
        let (left, right) = if shorter < MIN_LINES_TO_COMPARE_LINES {
            (&self.words, &other.words)
        } else {
            (&self.lines, &other.lines)
        };
        let common = count_common(left, right);
        let total = left.len() + right.len();
        let is_similar = common >= MIN_COMMON_REVISION_PARTS
            && 2 * common * 100 >= total * MIN_REVISION_SIMILARITY_PERCENT;
        let is_contained =
            shorter >= MIN_CONTAINED_LINES && common * 100 >= shorter * MIN_CONTAINED_LINES_PERCENT;
        (is_similar || is_contained).then(|| 2 * common * 1000 / total)
    }
}

/// Skips `<svg …>` at the start: its namespace and size are the same in unrelated pictures.
fn without_svg_root_tag(content: &str) -> &str {
    let content = content.trim_start();
    content
        .strip_prefix("<svg")
        .and_then(|rest| rest.split_once('>'))
        .map_or(content, |(_, rest)| rest)
}

/// Counts the values that two sorted lists have in common.
fn count_common(left: &[u64], right: &[u64]) -> usize {
    let (mut left, mut right) = (left.iter().peekable(), right.iter().peekable());
    let mut common = 0usize;
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        match a.cmp(b) {
            std::cmp::Ordering::Less => {
                left.next();
            }
            std::cmp::Ordering::Greater => {
                right.next();
            }
            std::cmp::Ordering::Equal => {
                common += 1;
                left.next();
                right.next();
            }
        }
    }
    common
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}
