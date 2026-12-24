//! Removes list indentation from the text between two cards.

use std::borrow::Cow;

use super::blocks::{MarkdownBlock, MarkdownBlockKind, is_blank, is_fence_close, parse_fence_open};
use super::list_math::{
    OpenListItems, indent_columns, starts_markdown_block, strip_indent_columns, trim_indent,
};
use super::rich::RichBlock;

/// Prepares the Markdown of successive [`RichBlock`]s for being parsed apart from the list items
/// that contain them.
///
/// A card (display math or a diagram) splits its list. The text after it is still indented for
/// its list item, so parsed on its own it would become an indented code block. This tracks the
/// open list items through a message and removes the indentation that belongs to items that
/// started before the split. Lines keep their nesting relative to each other, and code that is
/// indented inside its item stays code.
#[derive(Debug, Clone, Default)]
pub struct ListTextDedenter {
    /// Whether every block is parsed on its own, and not only the text after a card.
    each_block_alone: bool,
    items: OpenListItems,
    /// How many of the open items started before the current split.
    outer: usize,
    /// Columns to remove while `outer` is not zero.
    shift: usize,
    /// Code fence that is open inside a list item, as its character and length.
    pub(super) fence: Option<(char, usize)>,
    /// Whether the next line is the first one after a split.
    after_split: bool,
    previous_end: usize,
}

impl ListTextDedenter {
    /// Creates a dedenter for text that is parsed in one piece between two cards.
    #[must_use]
    pub fn between_cards() -> Self {
        Self::default()
    }

    /// Creates a dedenter for blocks that are each parsed on their own.
    #[must_use]
    pub fn for_single_blocks() -> Self {
        Self {
            each_block_alone: true,
            ..Self::default()
        }
    }

    /// Returns `markdown` without the indentation of list items that it is parsed apart from.
    ///
    /// Must be called for every block of `input` in order, cards included. `markdown` is the
    /// source of `block`, or that source with its inline math already rendered.
    pub fn dedent<'a>(
        &mut self,
        input: &str,
        block: &RichBlock,
        markdown: &'a str,
    ) -> Cow<'a, str> {
        let range = block.byte_range();
        let before = input.get(..range.start).unwrap_or("");
        // Only nested math starts after the indentation of its line.
        let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
        if line_start != self.previous_end {
            self.items.after_text = false;
        }
        self.previous_end = range.end;
        let first_line = input.get(line_start..).and_then(|rest| rest.lines().next());
        let (indent, _) = indent_columns(first_line.unwrap_or(""), 0);

        if self.each_block_alone {
            self.split();
        }
        match block {
            RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. } => {
                self.close_items(indent, true);
                self.fence = None;
                self.split();
                // Text directly below a formula continues its paragraph; a fence ends it.
                self.items.after_text = matches!(block, RichBlock::MathDisplay { .. });
                Cow::Borrowed(markdown)
            }
            RichBlock::Markdown(MarkdownBlock {
                kind: MarkdownBlockKind::CodeFence { .. },
                ..
            }) => {
                self.close_items(indent, true);
                self.items.after_text = false;
                self.after_split = false;
                if self.items.columns.len() == self.outer {
                    self.shift = self.shift.min(self.outer_column());
                }
                if self.shift == 0 {
                    return Cow::Borrowed(markdown);
                }
                let lines = markdown.split_inclusive('\n');
                Cow::Owned(
                    lines
                        .map(|line| strip_indent_columns(line, self.shift))
                        .collect(),
                )
            }
            RichBlock::Markdown(_) => {
                let is_changed = self.outer > 0;
                let mut out = String::new();
                for line in markdown.split_inclusive('\n') {
                    let new_indent = self.next_line(line.trim_end_matches(['\r', '\n']));
                    if !is_changed {
                        continue;
                    }
                    if let Some(new_indent) = new_indent {
                        // Rebuilt from spaces because a tab can straddle the removed columns.
                        out.extend(std::iter::repeat_n(' ', new_indent));
                        out.push_str(trim_indent(line));
                    } else {
                        out.push_str(line);
                    }
                }
                if is_changed {
                    Cow::Owned(out)
                } else {
                    Cow::Borrowed(markdown)
                }
            }
        }
    }

    /// Content column of the innermost item that started before the split.
    fn outer_column(&self) -> usize {
        self.outer
            .checked_sub(1)
            .and_then(|idx| self.items.columns.get(idx))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn split(&mut self) {
        self.outer = self.items.columns.len();
        self.shift = self.outer_column();
        self.after_split = true;
    }

    /// Closes the items that end before a line. Returns `true` for a lazy continuation line.
    fn close_items(&mut self, indent: usize, starts_block: bool) -> bool {
        let depth = self.items.columns.len();
        let is_lazy = self.items.enter_line(indent, starts_block);
        if self.items.columns.len() < depth {
            self.fence = None;
            self.outer = self.outer.min(self.items.columns.len());
            if self.outer == 0 {
                self.shift = 0;
            }
        }
        is_lazy
    }

    /// Advances past one line and returns its new indentation, or `None` to keep it as it is.
    fn next_line(&mut self, line: &str) -> Option<usize> {
        if is_blank(line) {
            self.items.after_text = false;
            return None;
        }
        let (indent, rest) = indent_columns(line, 0);
        // A delimiter in here is text, or it would have been a card.
        let is_lazy = self.close_items(indent, starts_markdown_block(rest));
        let is_first = std::mem::take(&mut self.after_split);
        let base = self.items.content_column();
        let is_outer_line = self.items.columns.len() == self.outer;

        if let Some((fence_char, fence_len)) = self.fence {
            if indent - base <= 3 && is_fence_close(rest, fence_char, fence_len) {
                self.fence = None;
            }
            return (self.outer > 0).then(|| indent.saturating_sub(self.shift));
        }

        let continues_text = self.items.after_text;
        let (column, text) = if is_lazy {
            (indent, rest)
        } else {
            self.items.open_items(indent, rest)
        };
        let starts_item = text.len() < rest.len();
        self.items.leave_line(column, text);
        let is_near = column.saturating_sub(self.items.content_column()) <= 3;
        if is_near && let Some((fence_char, fence_len, _)) = parse_fence_open(text) {
            self.fence = Some((fence_char, fence_len));
            self.items.after_text = false;
        }

        if self.outer == 0 {
            return None;
        }
        if is_outer_line && !is_lazy {
            // Items that follow the split become the outermost ones, so they start further left
            // than the text of the item that they are in.
            self.shift = self.shift.min(if starts_item { indent } else { base });
        }
        let is_plain_text = !starts_item && self.fence.is_none();
        let continues_split_text = is_first && continues_text;
        if is_plain_text && (is_lazy || (is_outer_line && (is_near || continues_split_text))) {
            return Some(0);
        }
        Some(indent.saturating_sub(self.shift))
    }
}
