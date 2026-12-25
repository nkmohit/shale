//! Incremental `O(N)` streaming Markdown block splitter.
//!
//! Designed for 120 FPS token streaming in GPUI: [`split_markdown_blocks`] partitions a
//! Markdown document into top-level structural blocks (fenced code blocks, headings,
//! GFM tables, blockquotes, lists, thematic breaks, and paragraphs) in a single linear
//! pass with zero extra crate dependencies.
//!
//! [`split_frozen_and_tail`] identifies the exact UTF-8 byte boundary separating
//! structurally complete, immutable prefix blocks from the active trailing block so the
//! renderer only needs to re-parse and re-layout the active tail during streaming.

mod blocks;
mod display_math;
mod fenced_code;
mod list_math;
mod list_text;
mod rich;

pub(crate) use fenced_code::extract_fenced_code;
pub use fenced_code::last_fenced_code_block;

pub use blocks::{MarkdownBlock, MarkdownBlockKind, split_frozen_and_tail, split_markdown_blocks};
pub use display_math::escape_math_fences;
pub(crate) use display_math::inline_math_limit;
pub use list_text::ListTextDedenter;
pub use rich::{
    RichBlock, split_finished_rich_blocks, split_rich_blocks, split_rich_frozen_and_tail,
};
