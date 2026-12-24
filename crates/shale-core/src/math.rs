//! Pure-Rust, zero-external-dependency LaTeX math lexer, parser, AST, and Unicode renderer.
//!
//! Designed for native GPU layout in GPUI and crisp Unicode/ASCII text fallback without
//! embedding WebView, KaTeX, or MathJax runtimes.
//!
//! Features:
//! - Inline `$...$` detection that is safe against escaped `\$` and currency strings
//!   such as `$100` or `$50 and $100`.
//! - Inline `\(...\)` and display `$$...$$` / `\[...\]` detection that leaves CommonMark
//!   escaped brackets such as `\[1\]` alone.
//! - Structured [`MathNode`] AST supporting superscripts (`^`), subscripts (`_`),
//!   fractions (`\frac{a}{b}`), roots (`\sqrt{x}`, `\sqrt[n]{x}`), Greek letters
//!   (`\alpha`..`\Omega`), calculus/logic/set operators (`\sum`, `\int`, `\prod`,
//!   `\infty`, `\approx`, `\le`, `\ge`, `\ne`, `\rightarrow`, `\forall`, `\exists`,
//!   `\in`, `\partial`, `\nabla`, and more), accents, delimiters (`\left...\right`),
//!   boxed results (`\boxed`), labels stacked over or under a base (`\overset`,
//!   `\underbrace`, `\xrightarrow`), equation tags (`\tag`), styled text (`\mathbb`,
//!   `\text`, `\mathrm`), and matrices
//!   (`\begin{pmatrix}...\end{pmatrix}`, `bmatrix`, `Bmatrix`, `vmatrix`, `Vmatrix`,
//!   `matrix`, `cases`, `aligned`).
//! - Strict input, token, nesting-depth, and matrix-cell bounds with zero panics on
//!   malformed or adversarial input.

use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::markdown::inline_math_limit;

/// Maximum input byte length accepted by the LaTeX math parser before truncating safely.
pub const MAX_MATH_INPUT_BYTES: usize = 64 * 1024;
/// Maximum number of lexer tokens processed in a single math expression.
pub const MAX_MATH_TOKENS: usize = 8_192;
/// Maximum recursive nesting depth for groups, fractions, roots, and environments.
pub const MAX_MATH_DEPTH: usize = 64;
/// Maximum total number of cells allowed inside a matrix/cases environment.
pub const MAX_MATRIX_CELLS: usize = 1_024;

/// Horizontal spacing hint inside a math expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MathSpace {
    /// Negative thin space (`\!`).
    Negative,
    /// Thin space (`\,`).
    Thin,
    /// Medium space (`\:` or `\;`).
    Medium,
    /// Regular word space (`\ `).
    Thick,
    /// Quad space (`\quad`).
    Quad,
    /// Double quad space (`\qquad`).
    QQuad,
}

/// Over/under accent decoration applied to a math expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccentKind {
    Hat,
    Bar,
    Overline,
    Tilde,
    Vec,
    Dot,
    Ddot,
    Underline,
    /// Horizontal brace above the expression (`\overbrace`).
    Overbrace,
    /// Horizontal brace below the expression (`\underbrace`).
    Underbrace,
}

/// Surrounding delimiter style for matrix and alignment environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatrixStyle {
    Plain,
    Paren,
    Bracket,
    Brace,
    Pipe,
    DoublePipe,
    Cases,
    Aligned,
}

/// Font / style wrapper inside math mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MathStyle {
    Roman,
    Bold,
    Italic,
    Blackboard,
    Calligraphic,
    Fraktur,
    Monospace,
}

/// Structured LaTeX math AST suitable for both GPUI vector/box layout and Unicode rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node", content = "data", rename_all = "snake_case")]
pub enum MathNode {
    /// Horizontal sequence of child math nodes.
    Row(Vec<MathNode>),
    /// Numeric literal (e.g. `42`, `3.14`).
    Number(String),
    /// Variable or symbol identifier (e.g. `x`, `α`, `Ω`).
    Identifier(String),
    /// Math operator, relation, or punctuation (e.g. `+`, `=`, `∑`, `∫`, `→`, `sin`).
    Operator(String),
    /// Upright prose text from `\text{...}` or `\mathrm{...}`.
    Text(String),
    /// Explicit spacing command.
    Space(MathSpace),
    /// Base with a superscript (`base^{sup}`).
    Superscript {
        base: Box<MathNode>,
        sup: Box<MathNode>,
    },
    /// Base with a subscript (`base_{sub}`).
    Subscript {
        base: Box<MathNode>,
        sub: Box<MathNode>,
    },
    /// Base with both a subscript and a superscript (`base_{sub}^{sup}`).
    SubSuperscript {
        base: Box<MathNode>,
        sub: Box<MathNode>,
        sup: Box<MathNode>,
    },
    /// Fraction (`\frac{numerator}{denominator}`).
    Fraction {
        numerator: Box<MathNode>,
        denominator: Box<MathNode>,
    },
    /// Square or nth root (`\sqrt{radicand}` or `\sqrt[index]{radicand}`).
    Radical {
        index: Option<Box<MathNode>>,
        radicand: Box<MathNode>,
    },
    /// Paired delimiters (`\left( ... \right)`).
    Delimited {
        left: String,
        right: String,
        body: Box<MathNode>,
    },
    /// Accented expression (`\hat{x}`, `\vec{v}`, `\overline{z}`).
    Accent {
        kind: AccentKind,
        body: Box<MathNode>,
    },
    /// Matrix, determinant, cases, or aligned grid.
    Matrix {
        style: MatrixStyle,
        rows: Vec<Vec<MathNode>>,
    },
    /// Styled expression (`\mathbb{R}`, `\mathbf{v}`, etc.).
    Styled {
        style: MathStyle,
        body: Box<MathNode>,
    },
    /// Framed expression (`\boxed{x}`).
    Boxed(Box<MathNode>),
    /// Base with labels centered above and/or below it (`\overset`, `\stackrel`,
    /// `\underset`, `\xrightarrow[under]{over}`, `\underbrace{base}_{under}`).
    Stacked {
        base: Box<MathNode>,
        over: Option<Box<MathNode>>,
        under: Option<Box<MathNode>>,
    },
    /// Equation tag as displayed, parentheses included (`\tag{1}` is stored as `(1)`).
    Tag(String),
    /// Unrecognized command or degraded malformed fragment preserved losslessly.
    RawFallback(String),
}

/// Detailed result from [`parse_latex_detailed`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMath {
    /// Root AST node.
    pub ast: MathNode,
    /// `true` if input length, token count, nesting depth, or matrix cell caps were reached.
    pub truncated: bool,
    /// Non-fatal parser diagnostics (e.g. unclosed braces or environments).
    pub warnings: Vec<String>,
}

/// Byte span of a detected inline or display math region inside prose text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathSpan {
    /// `true` for display math (`$$...$$`, `\[...\]`), `false` for inline (`$...$`,
    /// `\(...\)`).
    pub display: bool,
    /// Inclusive UTF-8 byte start of the opening delimiter.
    pub start: usize,
    /// Exclusive UTF-8 byte end after the closing delimiter.
    pub end: usize,
    /// Inclusive UTF-8 byte start of the inner LaTeX content.
    pub content_start: usize,
    /// Exclusive UTF-8 byte end of the inner LaTeX content.
    pub content_end: usize,
}

impl MathSpan {
    /// Returns the inner LaTeX source slice, or `""` if out of bounds.
    ///
    /// This is the verbatim slice: for a span that covers several blockquote lines it still
    /// contains their `>` markers. [`split_inline_math`] returns the LaTeX without them.
    #[must_use]
    pub fn content<'a>(&self, source: &'a str) -> &'a str {
        source
            .get(self.content_start..self.content_end)
            .unwrap_or("")
    }
}

/// A prose/math segment produced by [`split_inline_math`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum MathSegment {
    /// Plain non-math text (including escaped `\$` and currency values).
    Text(String),
    /// Parsed inline `$...$` or `\(...\)` expression.
    InlineMath { raw: String, parsed: MathNode },
    /// Parsed display `$$...$$` or `\[...\]` expression.
    DisplayMath { raw: String, parsed: MathNode },
}

/// Scans `text` in `O(N)` time and locates inline (`$...$`, `\(...\)`) and display (`$$...$$`,
/// `\[...\]`) math spans while skipping code spans, fenced code, escaped `\$`, and currency
/// literals such as `$100` or `$50 and $100`.
///
/// `\[` and `\(` are also CommonMark escapes for literal brackets. A `\[...\]` pair counts as
/// math only when it stands alone on its line(s) or its content looks like LaTeX, and a
/// `\(...\)` pair counts unless its content reads as ordinary words, or follows a name as in
/// `f\(x\)`. Neither is math in a web address. A display delimiter whose partner is in another
/// list item or behind a code fence is text.
#[must_use]
pub fn find_math_spans(text: &str) -> Vec<MathSpan> {
    scan_math_and_code(text).math
}

/// Result of one scan over prose: math spans and code regions, each in source order.
/// The two sets never overlap.
struct ProseScan {
    math: Vec<MathSpan>,
    /// Byte ranges of code spans and fenced code, delimiters included.
    code: Vec<Range<usize>>,
}

fn scan_math_and_code(text: &str) -> ProseScan {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut spans = Vec::new();
    let mut code = Vec::new();
    let mut i = 0usize;
    // End of the last web address in the text, whose `\(` and `\[` are always escapes.
    let mut address_end = 0usize;

    while i < n {
        // Skip fenced code nested in a list or blockquote (top-level fences are separate blocks).
        if matches!(bytes[i], b'`' | b'~')
            && let Some(fence_end) = fenced_code_end(text, i)
        {
            code.push(i..fence_end);
            i = fence_end;
            continue;
        }

        // Skip inline code spans (`...` or ```...```) so `$x$` inside backticks is untouched.
        if bytes[i] == b'`' {
            let tick_start = i;
            let tick_len = byte_run_len(bytes, i);
            i += tick_len;
            // An unclosed backtick run is plain text; advance past just the opening run.
            if let Some(close_end) = find_closing_backticks(bytes, i, tick_len) {
                code.push(tick_start..close_end);
                i = close_end;
            }
            continue;
        }

        // Handle backslash escapes, `\[...\]` display math, and `\(...\)` inline math.
        // Escapes are consumed in pairs, so a backslash seen here is never itself escaped.
        if bytes[i] == b'\\' {
            let follows_math = spans.last().is_some_and(|span: &MathSpan| span.end == i);
            if i >= address_end
                && let Some(span) = match_backslash_math(text, i, follows_math)
                && inline_math_limit(text, i, span.content_end).is_none()
            {
                i = span.end;
                spans.push(span);
                continue;
            }
            // Skip escaped byte (if ASCII) or just the backslash.
            i += 1;
            if i < n && bytes[i].is_ascii() {
                i += 1;
            }
            continue;
        }

        // The address of a link holds no math, whatever its characters look like.
        if bytes[i] == b']'
            && let Some(end) = link_address_end(bytes, i + 1)
        {
            i = end;
            continue;
        }
        if bytes[i] == b':' && i >= address_end && bytes[i..].starts_with(b"://") {
            address_end = i + bytes[i..]
                .iter()
                .take_while(|&&b| b.is_ascii_graphic() && !matches!(b, b'<' | b'>' | b'`' | b'|'))
                .count();
        }

        // Handle `$$...$$` display math or `$...$` inline math.
        if bytes[i] == b'$' {
            if i + 1 < n && bytes[i + 1] == b'$' {
                if let Some(content_end) = find_closing_double_dollar(bytes, i + 2)
                    && inline_math_limit(text, i, content_end).is_none()
                {
                    let close_end = content_end + 2;
                    spans.push(MathSpan {
                        display: true,
                        start: i,
                        end: close_end,
                        content_start: i + 2,
                        content_end,
                    });
                    i = close_end;
                    continue;
                }
                // Unclosed `$$`: advance past both dollars as plain text.
                i += 2;
                continue;
            }

            // Candidate single `$` inline math opener.
            if can_open_inline_dollar(text, i) {
                match scan_closing_inline_dollar(text, i + 1) {
                    InlineScanOutcome::Closed(close_idx) => {
                        spans.push(MathSpan {
                            display: false,
                            start: i,
                            end: close_idx + 1,
                            content_start: i + 1,
                            content_end: close_idx,
                        });
                        i = close_idx + 1;
                        continue;
                    }
                    InlineScanOutcome::AbortedAt(next_dollar) => {
                        // Treat earlier `$` as currency/plain text and continue from `next_dollar`.
                        i = next_dollar;
                        continue;
                    }
                    InlineScanOutcome::Unclosed => {
                        i += 1;
                        continue;
                    }
                }
            }
        }

        // Advance to next UTF-8 character boundary.
        i = next_char_boundary(text, i);
    }

    ProseScan { math: spans, code }
}

/// Splits `text` into alternating [`MathSegment::Text`], [`MathSegment::InlineMath`], and
/// [`MathSegment::DisplayMath`] segments.
///
/// Blockquote markers (`>`) that prefix the continuation lines of a quoted expression belong to
/// the Markdown container, so they are removed from the math before it is parsed.
#[must_use]
pub fn split_inline_math(text: &str) -> Vec<MathSegment> {
    let spans = find_math_spans(text);
    if spans.is_empty() {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![MathSegment::Text(text.to_owned())]
        };
    }

    let mut out = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor = 0usize;

    for span in spans {
        if span.start > cursor
            && let Some(prefix) = text.get(cursor..span.start)
            && !prefix.is_empty()
        {
            out.push(MathSegment::Text(prefix.to_owned()));
        }
        let raw = math_source_without_quote_markers(text, &span);
        let parsed = parse_latex(&raw);
        if span.display {
            out.push(MathSegment::DisplayMath { raw, parsed });
        } else {
            out.push(MathSegment::InlineMath { raw, parsed });
        }
        cursor = span.end;
    }

    if cursor < text.len()
        && let Some(tail) = text.get(cursor..)
        && !tail.is_empty()
    {
        out.push(MathSegment::Text(tail.to_owned()));
    }

    out
}

/// Renders Markdown prose containing inline/display LaTeX math into Markdown whose math is
/// crisp Unicode text.
///
/// The result is meant to be parsed as Markdown again, so Markdown-significant characters in
/// the math output are backslash-escaped (`$f * g$` becomes `f\*g`). Outside math, `\$`
/// becomes a literal `$`, while currency strings and code are left untouched.
///
/// When math output needed an escape, literal dollars in the surrounding prose are written as
/// `\$` instead. Otherwise two prices around the formula could pair up as a dollar math span
/// in the Markdown parser, which does not process the escapes inside such a span.
///
/// Text that starts with a block-level HTML tag goes to an HTML parser instead, so there the math
/// output is written with HTML entities.
#[must_use]
pub fn render_inline_math_unicode(text: &str) -> String {
    let scan = scan_math_and_code(text);
    let is_html = starts_html_block(text);
    let mut any_escaped = false;
    let rendered: Vec<String> = scan
        .math
        .iter()
        .map(|span| {
            let plain =
                parse_latex(&math_source_without_quote_markers(text, span)).render_unicode();
            if is_html {
                return escape_html(&plain);
            }
            let escaped = escape_markdown(&plain);
            any_escaped |= escaped.len() != plain.len();
            escaped
        })
        .collect();

    let mut out = String::with_capacity(text.len());
    let mut code = scan.code.iter().peekable();
    let mut cursor = 0usize;
    let mut copy_text = |out: &mut String, start: usize, end: usize| {
        let mut pos = start;
        while let Some(range) = code.next_if(|range| range.end <= end) {
            push_prose(out, &text[pos..range.start], any_escaped);
            out.push_str(&text[range.clone()]);
            pos = range.end;
        }
        push_prose(out, &text[pos..end], any_escaped);
    };

    for (span, math) in scan.math.iter().zip(&rendered) {
        copy_text(&mut out, cursor, span.start);
        if !is_html && starts_markdown_construct(&out, math) {
            out.push('\\');
        }
        out.push_str(math);
        cursor = span.end;
    }
    copy_text(&mut out, cursor, text.len());
    out
}

/// Parses a LaTeX math expression (without outer `$` / `$$` / `\[` delimiters) into a
/// structured [`MathNode`] AST. Never panics on any input.
#[must_use]
pub fn parse_latex(input: &str) -> MathNode {
    parse_latex_detailed(input).ast
}

/// Parses a LaTeX math expression and returns both the [`MathNode`] AST and diagnostic metadata.
#[must_use]
pub fn parse_latex_detailed(input: &str) -> ParsedMath {
    let mut warnings = Vec::new();
    let mut truncated = false;

    let bounded = if input.len() > MAX_MATH_INPUT_BYTES {
        truncated = true;
        warnings.push(format!(
            "math input exceeded {MAX_MATH_INPUT_BYTES} bytes and was truncated"
        ));
        floor_char_boundary(input, MAX_MATH_INPUT_BYTES)
    } else {
        input
    };

    let (tokens, lex_truncated) = tokenize(bounded);
    if lex_truncated {
        truncated = true;
        warnings.push(format!(
            "math token stream exceeded {MAX_MATH_TOKENS} tokens and was truncated"
        ));
    }

    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
        truncated,
        warnings,
        group_ends: None,
    };

    let ast = parser.parse_sequence(&[]);
    ParsedMath {
        ast,
        truncated: parser.truncated,
        warnings: parser.warnings,
    }
}

/// Convenience helper to parse `latex` and immediately render it as Unicode text.
#[must_use]
pub fn render_latex_unicode(latex: &str) -> String {
    parse_latex(latex).render_unicode()
}

impl MathNode {
    /// Returns `true` if this node carries no visual content.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Row(items) => items.iter().all(Self::is_empty),
            Self::Number(s)
            | Self::Identifier(s)
            | Self::Operator(s)
            | Self::Text(s)
            | Self::Tag(s)
            | Self::RawFallback(s) => s.is_empty(),
            Self::Space(_) => false,
            Self::Superscript { base, sup } => base.is_empty() && sup.is_empty(),
            Self::Subscript { base, sub } => base.is_empty() && sub.is_empty(),
            Self::SubSuperscript { base, sub, sup } => {
                base.is_empty() && sub.is_empty() && sup.is_empty()
            }
            Self::Fraction {
                numerator,
                denominator,
            } => numerator.is_empty() && denominator.is_empty(),
            Self::Radical { radicand, .. } => radicand.is_empty(),
            Self::Delimited { left, right, body } => {
                left.is_empty() && right.is_empty() && body.is_empty()
            }
            Self::Accent { body, .. } | Self::Styled { body, .. } | Self::Boxed(body) => {
                body.is_empty()
            }
            Self::Stacked { base, over, under } => {
                base.is_empty()
                    && over.as_ref().is_none_or(|label| label.is_empty())
                    && under.as_ref().is_none_or(|label| label.is_empty())
            }
            Self::Matrix { rows, .. } => rows.is_empty(),
        }
    }

    /// Counts total AST nodes (useful for complexity budgeting in GPU layout).
    #[must_use]
    pub fn node_count(&self) -> usize {
        match self {
            Self::Row(items) => 1 + items.iter().map(Self::node_count).sum::<usize>(),
            Self::Number(_)
            | Self::Identifier(_)
            | Self::Operator(_)
            | Self::Text(_)
            | Self::Space(_)
            | Self::Tag(_)
            | Self::RawFallback(_) => 1,
            Self::Superscript { base, sup } => 1 + base.node_count() + sup.node_count(),
            Self::Subscript { base, sub } => 1 + base.node_count() + sub.node_count(),
            Self::SubSuperscript { base, sub, sup } => {
                1 + base.node_count() + sub.node_count() + sup.node_count()
            }
            Self::Fraction {
                numerator,
                denominator,
            } => 1 + numerator.node_count() + denominator.node_count(),
            Self::Radical { index, radicand } => {
                1 + index.as_ref().map_or(0, |idx| idx.node_count()) + radicand.node_count()
            }
            Self::Delimited { body, .. }
            | Self::Accent { body, .. }
            | Self::Styled { body, .. }
            | Self::Boxed(body) => 1 + body.node_count(),
            Self::Stacked { base, over, under } => {
                1 + base.node_count()
                    + over.as_ref().map_or(0, |label| label.node_count())
                    + under.as_ref().map_or(0, |label| label.node_count())
            }
            Self::Matrix { rows, .. } => {
                1 + rows
                    .iter()
                    .flat_map(|row| row.iter())
                    .map(Self::node_count)
                    .sum::<usize>()
            }
        }
    }

    /// Returns `true` for relations, arrows, and binary operators that are set with space on
    /// both sides. Lets native layouts pad the same operators as [`Self::render_unicode`].
    #[must_use]
    pub fn is_spaced_operator(&self) -> bool {
        spacing_operator(self).is_some_and(is_spaced_binary_operator)
    }

    /// Renders this AST into crisp Unicode/ASCII pretty-text suitable for inline fallbacks,
    /// accessibility labels, copy-to-clipboard, and terminal previews.
    #[must_use]
    pub fn render_unicode(&self) -> String {
        let mut out = String::new();
        self.write_unicode(&mut out);
        out
    }

    fn write_unicode(&self, out: &mut String) {
        match self {
            Self::Row(items) => {
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        let prev = &items[idx - 1];
                        let prev_prev = if idx >= 2 {
                            Some(&items[idx - 2])
                        } else {
                            None
                        };
                        if needs_space_between(prev_prev, prev, item) {
                            out.push(' ');
                        }
                    }
                    item.write_unicode(out);
                }
            }
            Self::Number(s)
            | Self::Identifier(s)
            | Self::Text(s)
            | Self::Tag(s)
            | Self::RawFallback(s) => {
                out.push_str(s);
            }
            // Plain text has no frame, so only the framed content is written.
            Self::Boxed(body) => body.write_unicode(out),
            Self::Stacked { base, over, under } => {
                let base_text = base.render_unicode();
                // Braced bases already group themselves; see the brace accents below.
                let is_grouped = matches!(
                    base.as_ref(),
                    Self::Delimited { .. }
                        | Self::Accent {
                            kind: AccentKind::Overbrace | AccentKind::Underbrace,
                            ..
                        }
                );
                if is_grouped {
                    out.push_str(&base_text);
                } else {
                    write_grouped(&base_text, out);
                }
                if let Some(label) = under {
                    write_subscript(label, out);
                }
                if let Some(label) = over {
                    write_superscript(label, out);
                }
            }
            Self::Operator(op) => {
                out.push_str(op);
            }
            Self::Space(space) => match space {
                MathSpace::Negative => {}
                MathSpace::Thin | MathSpace::Medium | MathSpace::Thick => out.push(' '),
                MathSpace::Quad => out.push_str("  "),
                MathSpace::QQuad => out.push_str("    "),
            },
            Self::Superscript { base, sup } => {
                base.write_unicode(out);
                write_superscript(sup, out);
            }
            Self::Subscript { base, sub } => {
                base.write_unicode(out);
                write_subscript(sub, out);
            }
            Self::SubSuperscript { base, sub, sup } => {
                base.write_unicode(out);
                write_subscript(sub, out);
                write_superscript(sup, out);
            }
            Self::Fraction {
                numerator,
                denominator,
            } => {
                let num_str = numerator.render_unicode();
                let den_str = denominator.render_unicode();
                let wrap_num = needs_frac_parens(numerator, &num_str);
                let wrap_den = needs_frac_parens(denominator, &den_str);
                if wrap_num {
                    out.push('(');
                    out.push_str(&num_str);
                    out.push(')');
                } else {
                    out.push_str(&num_str);
                }
                out.push('/');
                if wrap_den {
                    out.push('(');
                    out.push_str(&den_str);
                    out.push(')');
                } else {
                    out.push_str(&den_str);
                }
            }
            Self::Radical { index, radicand } => {
                if let Some(idx) = index {
                    let idx_text = idx.render_unicode();
                    if let Some(sup_idx) = to_unicode_superscript(&idx_text) {
                        out.push_str(&sup_idx);
                    } else {
                        out.push('[');
                        out.push_str(&idx_text);
                        out.push(']');
                    }
                }
                out.push('√');
                let rad_text = radicand.render_unicode();
                if needs_radical_parens(radicand, &rad_text) {
                    out.push('(');
                    out.push_str(&rad_text);
                    out.push(')');
                } else {
                    out.push_str(&rad_text);
                }
            }
            Self::Delimited { left, right, body } => {
                out.push_str(left);
                body.write_unicode(out);
                out.push_str(right);
            }
            Self::Accent { kind, body } => {
                let inner = body.render_unicode();
                if matches!(kind, AccentKind::Overbrace | AccentKind::Underbrace) {
                    // Parentheses keep the extent of the brace visible: `(x + y)ₙ`.
                    write_grouped(&inner, out);
                } else if inner.chars().count() == 1 {
                    out.push_str(&inner);
                    out.push(accent_combining_char(*kind));
                } else {
                    match kind {
                        AccentKind::Overline | AccentKind::Bar => {
                            out.push_str("overline(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Underline => {
                            out.push_str("underline(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Vec => {
                            out.push_str("vec(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Hat => {
                            out.push_str("hat(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Tilde => {
                            out.push_str("tilde(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Dot => {
                            out.push_str("dot(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        AccentKind::Ddot => {
                            out.push_str("ddot(");
                            out.push_str(&inner);
                            out.push(')');
                        }
                        // Written by the brace branch above.
                        AccentKind::Overbrace | AccentKind::Underbrace => {}
                    }
                }
            }
            Self::Matrix { style, rows } => {
                let (open, close) = match style {
                    MatrixStyle::Plain | MatrixStyle::Aligned => ("", ""),
                    MatrixStyle::Paren => ("(", ")"),
                    MatrixStyle::Bracket => ("[", "]"),
                    MatrixStyle::Brace => ("{", "}"),
                    MatrixStyle::Pipe => ("|", "|"),
                    MatrixStyle::DoublePipe => ("‖", "‖"),
                    MatrixStyle::Cases => ("{ ", " }"),
                };
                out.push_str(open);
                for (r_idx, row) in rows.iter().enumerate() {
                    if r_idx > 0 {
                        out.push_str("; ");
                    }
                    for (c_idx, cell) in row.iter().enumerate() {
                        if c_idx > 0 {
                            out.push_str(", ");
                        }
                        cell.write_unicode(out);
                    }
                }
                out.push_str(close);
            }
            Self::Styled { style, body } => {
                let inner = body.render_unicode();
                if *style == MathStyle::Blackboard {
                    for ch in inner.chars() {
                        out.push(to_blackboard_bold(ch).unwrap_or(ch));
                    }
                } else {
                    out.push_str(&inner);
                }
            }
        }
    }
}

fn accent_combining_char(kind: AccentKind) -> char {
    match kind {
        AccentKind::Hat => '\u{0302}',
        AccentKind::Bar | AccentKind::Overline => '\u{0304}',
        AccentKind::Tilde => '\u{0303}',
        AccentKind::Vec => '\u{20D7}',
        AccentKind::Dot => '\u{0307}',
        AccentKind::Ddot => '\u{0308}',
        AccentKind::Underline => '\u{0332}',
        AccentKind::Overbrace => '\u{23DE}',
        AccentKind::Underbrace => '\u{23DF}',
    }
}

fn to_blackboard_bold(ch: char) -> Option<char> {
    match ch {
        'C' => Some('ℂ'),
        'H' => Some('ℍ'),
        'N' => Some('ℕ'),
        'P' => Some('ℙ'),
        'Q' => Some('ℚ'),
        'R' => Some('ℝ'),
        'Z' => Some('ℤ'),
        'A'..='Z' => {
            let offset = (ch as u32) - ('A' as u32);
            char::from_u32(0x1D538 + offset)
        }
        _ => None,
    }
}

fn to_unicode_superscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' | '−' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            'a' => 'ᵃ',
            'b' => 'ᵇ',
            'c' => 'ᶜ',
            'd' => 'ᵈ',
            'e' => 'ᵉ',
            'f' => 'ᶠ',
            'g' => 'ᵍ',
            'h' => 'ʰ',
            'j' => 'ʲ',
            'k' => 'ᵏ',
            'l' => 'ˡ',
            'm' => 'ᵐ',
            'o' => 'ᵒ',
            'p' => 'ᵖ',
            'r' => 'ʳ',
            's' => 'ˢ',
            't' => 'ᵗ',
            'u' => 'ᵘ',
            'v' => 'ᵛ',
            'w' => 'ʷ',
            'x' => 'ˣ',
            'y' => 'ʸ',
            'z' => 'ᶻ',
            'T' => 'ᵀ',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn to_unicode_subscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' | '−' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn write_superscript(sup: &MathNode, out: &mut String) {
    let text = sup.render_unicode();
    if text.is_empty() {
        return;
    }
    if let Some(pretty) = to_unicode_superscript(&text) {
        out.push_str(&pretty);
    } else if text.chars().count() == 1 {
        out.push('^');
        out.push_str(&text);
    } else {
        out.push_str("^(");
        out.push_str(&text);
        out.push(')');
    }
}

fn write_subscript(sub: &MathNode, out: &mut String) {
    let text = sub.render_unicode();
    if text.is_empty() {
        return;
    }
    if let Some(pretty) = to_unicode_subscript(&text) {
        out.push_str(&pretty);
    } else if text.chars().count() == 1 {
        out.push('_');
        out.push_str(&text);
    } else {
        out.push_str("_(");
        out.push_str(&text);
        out.push(')');
    }
}

/// Writes `text`, wrapped in parentheses when it consists of several spaced terms.
fn write_grouped(text: &str, out: &mut String) {
    if text.contains(' ') {
        out.push('(');
        out.push_str(text);
        out.push(')');
    } else {
        out.push_str(text);
    }
}

fn needs_frac_parens(node: &MathNode, rendered: &str) -> bool {
    if rendered.is_empty() {
        return false;
    }
    match node {
        MathNode::Number(_) | MathNode::Identifier(_) | MathNode::Text(_) => false,
        MathNode::Row(items) if items.len() <= 1 => items
            .first()
            .is_some_and(|n| needs_frac_parens(n, rendered)),
        MathNode::Delimited { .. } => false,
        MathNode::Row(_) | MathNode::Fraction { .. } => true,
        _ => rendered.contains(' '),
    }
}

fn needs_radical_parens(node: &MathNode, rendered: &str) -> bool {
    match node {
        MathNode::Number(_) | MathNode::Identifier(_) => false,
        MathNode::Delimited { .. } => false,
        MathNode::Row(items) if items.len() == 1 => items
            .first()
            .is_some_and(|n| needs_radical_parens(n, rendered)),
        _ => rendered.chars().count() > 1,
    }
}

fn is_spaced_binary_operator(op: &str) -> bool {
    // A negated operator is spaced like the operator that it negates.
    let op = op.strip_suffix(COMBINING_SLASH).unwrap_or(op);
    matches!(
        op,
        "+" | "-"
            | "−"
            | "="
            | "<"
            | ">"
            | "≤"
            | "≥"
            | "≠"
            | "≈"
            | "≡"
            | "≅"
            | "≃"
            | "∼"
            | "∝"
            | "±"
            | "∓"
            | "×"
            | "÷"
            | "·"
            | "→"
            | "←"
            | "↔"
            | "⇒"
            | "⇐"
            | "⇔"
            | "↦"
            | "∈"
            | "∉"
            | "∋"
            | "⊂"
            | "⊃"
            | "⊆"
            | "⊇"
            | "∪"
            | "∩"
            | "∧"
            | "∨"
            | "⊕"
            | "⊗"
            | "⊢"
            | "⊨"
            | "≪"
            | "≫"
            | "∖"
            | "∣"
            | "∤"
            | "∦"
            | "≜"
            | "≔"
            | "≕"
            | "≐"
            | "≍"
            | "≊"
            | "∽"
            | "≦"
            | "≧"
            | "≨"
            | "≩"
            | "⪇"
            | "⪈"
            | "≮"
            | "≯"
            | "≰"
            | "≱"
            | "≲"
            | "≳"
            | "≶"
            | "≷"
            | "≺"
            | "≻"
            | "⪯"
            | "⪰"
            | "⊀"
            | "⊁"
            | "≁"
            | "≄"
            | "≇"
            | "≉"
            | "≢"
            | "∌"
            | "⊄"
            | "⊅"
            | "⊈"
            | "⊉"
            | "⊊"
            | "⊋"
            | "⊏"
            | "⊐"
            | "⊑"
            | "⊒"
            | "⊣"
            | "⊩"
            | "⊬"
            | "⊭"
            | "⊲"
            | "⊳"
            | "⊴"
            | "⊵"
            | "⋈"
            | "⟶"
            | "⟵"
            | "⟷"
            | "⟹"
            | "⟸"
            | "⟺"
            | "⟼"
            | "↩"
            | "↪"
            | "↠"
            | "↞"
            | "↣"
            | "↢"
            | "⇝"
            | "⇀"
            | "⇁"
            | "↼"
            | "↽"
            | "⇌"
            | "⇋"
            | "⇄"
            | "⇆"
            | "⇉"
            | "⇇"
            | "↮"
            | "↛"
            | "↚"
            | "⇏"
            | "⇍"
            | "⇎"
            | "⇛"
            | "⇚"
            | "⋄"
            | "†"
            | "‡"
            | "⊖"
            | "⊘"
            | "⊎"
            | "⊔"
            | "⊓"
            | "⨿"
            | "≀"
            | "⋉"
            | "⋊"
            | "⊞"
            | "⊟"
            | "⊠"
            | "⊡"
    )
}

fn is_prefix_big_operator(node: &MathNode) -> bool {
    match node {
        MathNode::Operator(op) => matches!(
            op.as_str(),
            "∑" | "∫"
                | "∬"
                | "∭"
                | "∮"
                | "∏"
                | "∐"
                | "⋃"
                | "⋂"
                | "⨁"
                | "⨂"
                | "⨀"
                | "⨄"
                | "⨆"
                | "⋁"
                | "⋀"
                | "lim"
                | "limsup"
                | "liminf"
                | "sin"
                | "cos"
                | "tan"
                | "cot"
                | "sec"
                | "csc"
                | "log"
                | "ln"
                | "exp"
                | "det"
                | "max"
                | "min"
                | "sup"
                | "inf"
                | "arg"
                | "deg"
                | "gcd"
                | "dim"
                | "ker"
                | "Pr"
        ),
        MathNode::Subscript { base, .. }
        | MathNode::Superscript { base, .. }
        | MathNode::SubSuperscript { base, .. }
        | MathNode::Stacked { base, .. } => is_prefix_big_operator(base),
        _ => false,
    }
}

/// Returns the operator that decides the spacing around `node`, looking through labels stacked
/// on it so that `\overset{def}{=}` and `\xrightarrow{f}` are spaced like `=` and `→`.
fn spacing_operator(node: &MathNode) -> Option<&str> {
    match node {
        MathNode::Operator(op) => Some(op),
        MathNode::Stacked { base, .. } => spacing_operator(base),
        _ => None,
    }
}

/// Returns `true` for nodes that must not run into their neighbors. The lexer drops source
/// whitespace, so an unknown command would otherwise read as `A\cmdB`.
fn is_isolated_atom(node: &MathNode) -> bool {
    match node {
        MathNode::RawFallback(_) | MathNode::Boxed(_) | MathNode::Tag(_) => true,
        MathNode::Subscript { base, .. }
        | MathNode::Superscript { base, .. }
        | MathNode::SubSuperscript { base, .. } => is_isolated_atom(base),
        MathNode::Row(items) => items.first().is_some_and(is_isolated_atom),
        _ => false,
    }
}

fn is_open_punct(node: &MathNode) -> bool {
    matches!(node, MathNode::Operator(op) if matches!(op.as_str(), "(" | "[" | "{" | "⟨" | "⌊" | "⌈"))
}

fn is_close_or_punct(node: &MathNode) -> bool {
    matches!(node, MathNode::Operator(op) if matches!(op.as_str(), ")" | "]" | "}" | "⟩" | "⌋" | "⌉" | "," | ";" | ":" | "!" | "."))
}

/// Returns `true` for punctuation that the lexer does not see as an operator, because elsewhere it
/// can be a term of its own (`x = ?`, `= .5`).
fn is_trailing_punct(node: &MathNode) -> bool {
    match node {
        MathNode::Identifier(s) => matches!(s.as_str(), "." | "?"),
        MathNode::Text(s) => s.starts_with(['.', ',', ';', ':', '?', '!', '%']),
        _ => false,
    }
}

fn is_unary_sign(op: &str) -> bool {
    matches!(op, "+" | "-" | "−" | "±" | "∓")
}

fn needs_space_between(prev_prev: Option<&MathNode>, prev: &MathNode, next: &MathNode) -> bool {
    if matches!(prev, MathNode::Space(_)) || matches!(next, MathNode::Space(_)) {
        return false;
    }
    if is_open_punct(prev) || is_close_or_punct(next) {
        return false;
    }
    if is_isolated_atom(prev) && is_trailing_punct(next) {
        return false;
    }
    if let Some(op) = spacing_operator(prev) {
        if op == "," || op == ";" {
            return true;
        }
        // Unary sign (at start of row or right after another operator / opening delimiter)
        // attaches directly to its operand: `-x`, `= -1`, `(-x)`.
        if is_unary_sign(op) {
            let preceded_by_operator_or_open = prev_prev.is_none_or(|node| {
                spacing_operator(node).is_some_and(|p| {
                    is_spaced_binary_operator(p) || matches!(p, "(" | "[" | "{" | "," | ";" | ":")
                })
            });
            if preceded_by_operator_or_open {
                return false;
            }
        }
        if is_spaced_binary_operator(op) {
            return true;
        }
    }
    if (is_isolated_atom(prev) && !is_open_punct(next)) || is_isolated_atom(next) {
        // `\text{Answer: }` carries its own space verbatim.
        let already_spaced = matches!(prev, MathNode::Text(t) if t.ends_with(char::is_whitespace))
            || matches!(next, MathNode::Text(t) if t.starts_with(char::is_whitespace));
        return !already_spaced;
    }
    if next.is_spaced_operator() {
        return true;
    }
    is_prefix_big_operator(prev) && !is_open_punct(next)
}

// ---------------------------------------------------------------------------
// Inline / Display Math Scanner Helpers
// ---------------------------------------------------------------------------

enum InlineScanOutcome {
    Closed(usize),
    AbortedAt(usize),
    Unclosed,
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut j = idx;
    while j > 0 && bytes[j - 1] == b'\\' {
        backslashes += 1;
        j -= 1;
    }
    backslashes % 2 == 1
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> &str {
    if max_bytes >= s.len() {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

fn find_closing_backticks(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
    let n = bytes.len();
    let mut i = start;
    while i < n {
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i < n && bytes[i] == b'`' {
                run += 1;
                i += 1;
            }
            if run == tick_len {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn find_closing_double_dollar(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i + 1 < bytes.len() {
        match bytes[i] {
            // Code spans bind tighter than math, so math never reaches into one.
            b'`' => return None,
            b'\\' => i += 2,
            b'$' if bytes[i + 1] == b'$' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Length of the run of bytes equal to `bytes[start]` beginning at `start`.
fn byte_run_len(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .take_while(|&&b| b == bytes[start])
        .count()
}

/// Returns `true` if only indentation, blockquote markers, and list markers precede `idx` on
/// its line.
fn has_only_container_prefix(bytes: &[u8], idx: usize) -> bool {
    let is_prefix_byte = |b: &u8| {
        b.is_ascii_digit() || matches!(b, b' ' | b'\t' | b'>' | b'-' | b'+' | b'*' | b'.' | b')')
    };
    bytes[..idx]
        .iter()
        .rev()
        .take_while(|&&b| b != b'\n')
        .all(is_prefix_byte)
}

/// If a code fence opens at `start`, returns the end of the fenced code (the end of `text`
/// when the fence is unclosed, as in a message that is still streaming).
fn fenced_code_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let fence = bytes[start];
    // Checked before the run is counted, so that a long run of `~` in a line is not counted again
    // from each of its characters.
    if !has_only_container_prefix(bytes, start) {
        return None;
    }
    let fence_len = byte_run_len(bytes, start);
    if fence_len < 3 {
        return None;
    }
    let mut lines = text[start + fence_len..].split_inclusive('\n');
    let info = lines.next().unwrap_or("");
    // A backtick after a backtick fence means this is an inline code span instead.
    if fence == b'`' && info.contains('`') {
        return None;
    }
    let mut end = start + fence_len + info.len();
    for line in lines {
        end += line.len();
        let body = line
            .trim_start_matches([' ', '\t', '>'])
            .trim_end()
            .as_bytes();
        if body.len() >= fence_len && body.iter().all(|&b| b == fence) {
            break;
        }
    }
    Some(end)
}

/// If `start` is right behind the `]` of an inline link or image, returns the end of its address.
fn link_address_end(bytes: &[u8], start: usize) -> Option<usize> {
    // The Markdown parser allows this many nested parentheses. The limit also keeps the scan
    // linear for many `](` without an end.
    const MAX_NESTED_PARENS: usize = 32;

    let is_space = |b: &&u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    if bytes.get(start) != Some(&b'(') {
        return None;
    }
    let mut i = start + 1;
    i += bytes[i..].iter().take_while(is_space).count();
    let address_start = i;
    let in_angle_brackets = bytes.get(i) == Some(&b'<');
    if in_angle_brackets {
        i += 1;
    }
    let mut nested_parens = 0usize;
    loop {
        match *bytes.get(i)? {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 1,
            b'\n' | b'<' if in_angle_brackets => return None,
            b'>' if in_angle_brackets => {
                i += 1;
                break;
            }
            _ if in_angle_brackets => {}
            b'(' if nested_parens == MAX_NESTED_PARENS => return None,
            b'(' => nested_parens += 1,
            b')' if nested_parens == 0 => break,
            b')' => nested_parens -= 1,
            b if b.is_ascii_whitespace() => break,
            _ => {}
        }
        i += 1;
    }
    // Only a title can stand between the address and the closing parenthesis.
    let next = bytes[i..].iter().find(|b| !is_space(b))?;
    let has_title = bytes[i].is_ascii_whitespace() && matches!(next, b'"' | b'\'' | b'(');
    (i > address_start && nested_parens == 0 && (*next == b')' || has_title)).then_some(i)
}

/// Returns `true` if the text before `start` ends in a name, code, or another pair of brackets,
/// so that a parenthesis at `start` holds arguments, as in `f(x)`. Emphasis is looked through.
fn follows_name(bytes: &[u8], start: usize) -> bool {
    bytes[..start]
        .iter()
        .rev()
        .find(|b| **b != b'*')
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'`' | b')' | b']'))
}

/// Matches `\[...\]` or `\(...\)` math opening at the backslash at `start`. `follows_math` tells
/// that another expression ends there.
fn match_backslash_math(text: &str, start: usize, follows_math: bool) -> Option<MathSpan> {
    let bytes = text.as_bytes();
    let (display, close) = match bytes.get(start + 1) {
        Some(b'[') => (true, b']'),
        Some(b'(') => (false, b')'),
        _ => return None,
    };
    let content_start = start + 2;
    let content_end = find_closing_backslash_delimiter(bytes, content_start, close)?;
    let end = content_end + 2;
    let content = &text[content_start..content_end];
    if content.trim().is_empty() {
        return None;
    }
    let is_math = if display {
        stands_alone(bytes, start, end)
            || has_latex_syntax(content)
            || (content.contains('=') && !has_prose_word(content))
    } else {
        has_latex_syntax(content)
            || ((content.contains('=') || !has_prose_word(content))
                && (follows_math || !follows_name(bytes, start)))
    };
    is_math.then_some(MathSpan {
        display,
        start,
        end,
        content_start,
        content_end,
    })
}

/// Finds the backslash of the `\]` or `\)` that closes math whose content begins at `start`.
///
/// The search gives up at the next `\[` or `\(`: these cannot nest, and stopping there keeps
/// the whole scan linear because every opener only looks as far as the one after it. It also
/// gives up at a backtick, since code binds tighter than math, and inline math ends at a
/// blank line just like `$...$`.
fn find_closing_backslash_delimiter(bytes: &[u8], start: usize, close: u8) -> Option<usize> {
    let mut i = start;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'`' => return None,
            b'\\' => match bytes[i + 1] {
                next if next == close => return Some(i),
                b'[' | b'(' => return None,
                _ => i += 2,
            },
            b'\n'
                if close == b')'
                    && (bytes[i + 1] == b'\n' || bytes[i + 1..].starts_with(b"\r\n")) =>
            {
                return None;
            }
            _ => i += 1,
        }
    }
    None
}

/// Returns `true` if `start..end` is a block of its own: nothing but whitespace shares its
/// first and last line, except for the markers of a quote. A block of several lines may also begin
/// right after a list marker, whereas a single line there is more likely an escaped checkbox
/// (`- \[x\]`).
fn stands_alone(bytes: &[u8], start: usize, end: usize) -> bool {
    let is_inline_space = |b: &&u8| matches!(b, b' ' | b'\t' | b'\r');
    let before = bytes[..start]
        .iter()
        .rev()
        .find(|b| !is_inline_space(b) && **b != b'>');
    let after = bytes[end..].iter().find(|b| !is_inline_space(b));
    let opens_block = matches!(before, None | Some(b'\n'))
        || (bytes[start..end].contains(&b'\n') && has_only_container_prefix(bytes, start));
    opens_block && matches!(after, None | Some(b'\n'))
}

/// Returns `true` if `content` holds a LaTeX command, superscript, or subscript, as opposed to
/// escaped punctuation (`\_`), a footnote label (`^1`), a URL, or a `snake_case` name.
fn has_latex_syntax(content: &str) -> bool {
    // Dollar math inside escaped brackets is its own span, unless it sits in a `\text{...}`.
    if content.contains("://") || (content.contains('$') && !content.contains(r"\text")) {
        return false;
    }
    let bytes = content.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let next = bytes.get(i + 1);
        let has_base = i > 0 && !bytes[i - 1].is_ascii_whitespace();
        let has_script = next.is_some_and(|b| !b.is_ascii_whitespace());
        match bytes[i] {
            b'\\' => {
                if next.is_some_and(u8::is_ascii_alphabetic) {
                    return true;
                }
                i += 2;
                continue;
            }
            b'^' if has_base && has_script => return true,
            b'_' if has_base && has_script => {
                let is_word = |b: &&u8| b.is_ascii_alphanumeric();
                let base_len = bytes[..i].iter().rev().take(3).take_while(is_word).count();
                let sub_len = bytes[i + 1..].iter().take(3).take_while(is_word).count();
                if next == Some(&b'{') || (base_len < 3 && sub_len < 3) {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Returns `true` if `content` has a run of three or more letters that is not all uppercase.
/// Products of variables (`xy`) and point names (`ABC`) do not count as words.
fn has_prose_word(content: &str) -> bool {
    content
        .split(|c: char| !c.is_alphabetic())
        .any(|run| run.chars().count() >= 3 && !run.chars().all(char::is_uppercase))
}

fn can_open_inline_dollar(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    if is_escaped(bytes, idx) {
        return false;
    }
    // Must have a following character that is not whitespace and not `$`.
    let Some(&next) = bytes.get(idx + 1) else {
        return false;
    };
    !matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b'$')
}

fn can_close_inline_dollar(text: &str, idx: usize) -> bool {
    let bytes = text.as_bytes();
    if idx == 0 || is_escaped(bytes, idx) {
        return false;
    }
    // Closing `$` cannot be immediately preceded by whitespace or an opening `(`.
    let prev = bytes[idx - 1];
    if matches!(prev, b' ' | b'\t' | b'\n' | b'\r' | b'(') {
        return false;
    }
    // Closing `$` cannot be immediately followed by an ASCII digit (protects `$50-$100`, `($50)($100)`).
    if let Some(&next) = bytes.get(idx + 1)
        && next.is_ascii_digit()
    {
        return false;
    }
    true
}

fn scan_closing_inline_dollar(text: &str, start: usize) -> InlineScanOutcome {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut i = start;

    while i < n {
        // Inline math cannot span across a blank line.
        if bytes[i] == b'\n' {
            if bytes.get(i + 1) == Some(&b'\n')
                || (bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n'))
            {
                return InlineScanOutcome::Unclosed;
            }
            i += 1;
            continue;
        }

        if bytes[i] == b'\\' {
            i += 1;
            if i < n && bytes[i].is_ascii() {
                i += 1;
            }
            continue;
        }

        // Code spans bind tighter than math, so math never reaches into one.
        if bytes[i] == b'`' {
            return InlineScanOutcome::Unclosed;
        }

        if bytes[i] == b'$' {
            // Double dollar `$$` aborts an open single-dollar candidate so `$$...$$` can match.
            if bytes.get(i + 1) == Some(&b'$') {
                return InlineScanOutcome::AbortedAt(i);
            }
            if can_close_inline_dollar(text, i) {
                return InlineScanOutcome::Closed(i);
            }
            // Unescaped `$` that is not a valid closer (e.g. `$50 and $100`, `$50 to $x$`):
            // abort the earlier candidate and re-evaluate starting at this `$`.
            return InlineScanOutcome::AbortedAt(i);
        }

        i += 1;
    }

    InlineScanOutcome::Unclosed
}

/// Returns the LaTeX source of `span` without the blockquote markers that prefix its
/// continuation lines.
///
/// At most as many markers are removed per line as precede the opening delimiter on its own
/// line, so a relation such as `> > b` inside a single-level quote keeps its second `>`.
#[must_use]
pub fn math_source_without_quote_markers(text: &str, span: &MathSpan) -> String {
    let content = span.content(text);
    // Checked first so that many single-line spans on one long line stay `O(N)` overall.
    let Some((first_line, continuation)) = content.split_once('\n') else {
        return content.to_owned();
    };

    let before_span = text.get(..span.start).unwrap_or("");
    let opener_line_prefix = before_span
        .rsplit_once('\n')
        .map_or(before_span, |(_, line)| line);
    let (quote_depth, _) = strip_quote_markers(opener_line_prefix, usize::MAX);
    if quote_depth == 0 {
        return content.to_owned();
    }

    let mut out = String::with_capacity(content.len());
    out.push_str(first_line);
    for line in continuation.split('\n') {
        out.push('\n');
        out.push_str(strip_quote_markers(line, quote_depth).1);
    }
    out
}

/// Strips up to `max_depth` leading blockquote markers (each with its optional following space)
/// and returns how many were removed together with the rest of the line.
///
/// Any indentation is accepted before a marker because quotes nested in list items are indented.
fn strip_quote_markers(line: &str, max_depth: usize) -> (usize, &str) {
    let mut rest = line;
    let mut depth = 0usize;
    while depth < max_depth
        && let Some(after) = rest.trim_start_matches([' ', '\t']).strip_prefix('>')
    {
        rest = after.strip_prefix(' ').unwrap_or(after);
        depth += 1;
    }
    (depth, rest)
}

/// Appends non-math, non-code Markdown, writing every literal dollar as `$`, or as `\$` when
/// `escape_dollars` is set. All other escapes are kept for the Markdown parser.
fn push_prose(out: &mut String, text: &str, escape_dollars: bool) {
    let dollar = if escape_dollars { r"\$" } else { "$" };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '$' => out.push_str(dollar),
            '\\' => {
                if chars.next_if_eq(&'$').is_some() {
                    out.push_str(dollar);
                } else {
                    out.push('\\');
                    // Consume the pair so that `\\$` stays an escaped backslash and a dollar.
                    out.extend(chars.next_if_eq(&'\\'));
                }
            }
            _ => out.push(ch),
        }
    }
}

/// Backslash-escapes every character that inline Markdown (GFM plus dollar math) could
/// interpret, so that rendered math survives Markdown parsing as literal text.
fn escape_markdown(plain: &str) -> String {
    let mut out = String::with_capacity(plain.len());
    for ch in plain.chars() {
        if matches!(
            ch,
            '*' | '_' | '[' | ']' | '<' | '>' | '\\' | '`' | '~' | '|' | '&' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Escapes the characters that an HTML parser would read as a tag or an entity.
fn escape_html(plain: &str) -> String {
    plain
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Returns `true` if `text` starts with one of the tags that begin an HTML block in CommonMark,
/// where Markdown is not parsed.
fn starts_html_block(text: &str) -> bool {
    const BLOCK_TAGS: &str = " address article aside base basefont blockquote body caption center \
        col colgroup dd details dialog dir div dl dt fieldset figcaption figure footer form frame \
        frameset h1 h2 h3 h4 h5 h6 head header hr html iframe legend li link main menu menuitem \
        nav noframes ol optgroup option p param pre script search section style summary table \
        tbody td textarea tfoot th thead title tr track ul ";

    let Some(tag) = text.trim_start().strip_prefix('<') else {
        return false;
    };
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name_len = tag.bytes().take_while(u8::is_ascii_alphanumeric).count();
    let (name, rest) = tag.split_at(name_len);
    let ends_name = matches!(
        rest.bytes().next(),
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
    );
    ends_name
        && BLOCK_TAGS
            .split_ascii_whitespace()
            .any(|block_tag| block_tag.eq_ignore_ascii_case(name))
}

/// Returns `true` if appending `math` to `out` would form Markdown from a character that is
/// harmless elsewhere: a list, heading, or setext underline at the start of a line, or a link
/// target straight after a closing bracket.
fn starts_markdown_construct(out: &str, math: &str) -> bool {
    match math.chars().next() {
        Some('+' | '-' | '#' | '=') => {
            let line_prefix = out.trim_end_matches([' ', '\t']);
            line_prefix.is_empty() || line_prefix.ends_with('\n')
        }
        Some('(') => out.ends_with(']'),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Command(String),
    Number(String),
    Ident(String),
    Operator(String),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Caret,
    Underscore,
    Ampersand,
    DoubleBackslash,
    RawTextArg(String),
}

fn tokenize(input: &str) -> (Vec<Token>, bool) {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    let mut truncated = false;

    while let Some((idx, ch)) = chars.next() {
        if tokens.len() >= MAX_MATH_TOKENS {
            truncated = true;
            break;
        }

        if ch.is_whitespace() {
            continue;
        }

        match ch {
            '{' => tokens.push(Token::LBrace),
            '}' => tokens.push(Token::RBrace),
            '[' => tokens.push(Token::LBracket),
            ']' => tokens.push(Token::RBracket),
            '^' => tokens.push(Token::Caret),
            '_' => tokens.push(Token::Underscore),
            '&' => tokens.push(Token::Ampersand),
            '\\' => {
                let Some(&(_, next_ch)) = chars.peek() else {
                    tokens.push(Token::Operator("\\".to_owned()));
                    continue;
                };
                if next_ch == '\\' {
                    chars.next();
                    tokens.push(Token::DoubleBackslash);
                } else if next_ch.is_ascii_alphabetic() {
                    let cmd_start = idx + 1;
                    let mut cmd_end = cmd_start;
                    while let Some(&(c_idx, c)) = chars.peek() {
                        if c.is_ascii_alphabetic() {
                            cmd_end = c_idx + c.len_utf8();
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    let name = input.get(cmd_start..cmd_end).unwrap_or("").to_owned();
                    let is_text_cmd = matches!(
                        name.as_str(),
                        "text" | "textrm" | "textbf" | "textit" | "operatorname" | "tag"
                    );
                    let is_tag = name == "tag";
                    tokens.push(Token::Command(name));
                    if is_tag && matches!(chars.peek(), Some(&(_, '*'))) {
                        chars.next();
                        tokens.push(Token::Operator("*".to_owned()));
                    }

                    // For `\text{...}` preserve spaces verbatim inside the braced argument.
                    if is_text_cmd {
                        while let Some(&(_, ws)) = chars.peek() {
                            if ws.is_whitespace() {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if matches!(chars.peek(), Some(&(_, '{'))) {
                            let group_start = chars.clone();
                            chars.next(); // consume '{'
                            let mut depth = 1usize;
                            let mut buf = String::new();
                            let mut has_command = false;
                            for (_, tc) in chars.by_ref() {
                                if is_tag && tc == '\\' {
                                    has_command = true;
                                    break;
                                } else if tc == '{' {
                                    depth += 1;
                                    buf.push(tc);
                                } else if tc == '}' {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                    buf.push(tc);
                                } else {
                                    buf.push(tc);
                                }
                            }
                            if has_command {
                                // `\tag{$\ast$}` holds math, so lex the group normally.
                                chars = group_start;
                            } else {
                                tokens.push(Token::RawTextArg(buf));
                            }
                        }
                    }
                } else {
                    // Single-character symbol command like `\,`, `\;`, `\{`, `\}`, `\$`, `\|`, `\ `.
                    chars.next();
                    tokens.push(Token::Command(next_ch.to_string()));
                }
            }
            '0'..='9' => {
                let start = idx;
                let mut end = idx + ch.len_utf8();
                let mut saw_dot = false;
                while let Some(&(c_idx, c)) = chars.peek() {
                    if c.is_ascii_digit() {
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else if c == '.' && !saw_dot {
                        saw_dot = true;
                        end = c_idx + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Number(
                    input.get(start..end).unwrap_or("").to_owned(),
                ));
            }
            c if is_math_operator_char(c) => {
                let rendered = if c == '-' {
                    "−".to_owned()
                } else {
                    c.to_string()
                };
                tokens.push(Token::Operator(rendered));
            }
            c => {
                tokens.push(Token::Ident(c.to_string()));
            }
        }
    }

    (tokens, truncated)
}

fn is_math_operator_char(c: char) -> bool {
    matches!(
        c,
        '+' | '-' | '=' | '<' | '>' | '*' | '/' | '!' | ',' | ';' | ':' | '(' | ')' | '|' | '\''
    )
}

// ---------------------------------------------------------------------------
// Recursive-Descent Parser (Depth-Bounded, Zero-Panic)
// ---------------------------------------------------------------------------

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
    truncated: bool,
    warnings: Vec<String>,
    /// For each `{` that is closed, the position after its `}`. Filled on first use.
    group_ends: Option<HashMap<usize, usize>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopCondition {
    RBrace,
    RBracket,
    RightCommand,
    EndEnvironment,
    MatrixSep,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn should_stop(&self, stops: &[StopCondition]) -> bool {
        let Some(tok) = self.peek() else {
            return true;
        };
        for stop in stops {
            match (stop, tok) {
                (StopCondition::RBrace, Token::RBrace)
                | (StopCondition::RBracket, Token::RBracket)
                | (StopCondition::MatrixSep, Token::Ampersand | Token::DoubleBackslash) => {
                    return true;
                }
                (StopCondition::RightCommand, Token::Command(cmd)) if cmd == "right" => {
                    return true;
                }
                (StopCondition::EndEnvironment, Token::Command(cmd)) if cmd == "end" => {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn parse_sequence(&mut self, stops: &[StopCondition]) -> MathNode {
        if self.depth >= MAX_MATH_DEPTH {
            self.truncated = true;
            self.warnings.push(format!(
                "math nesting depth exceeded {MAX_MATH_DEPTH}; truncating subtree"
            ));
            // Consume remaining tokens up to the enclosing boundary to ensure forward progress.
            let mut raw = String::new();
            while !self.should_stop(stops) {
                if let Some(tok) = self.next() {
                    raw.push_str(&token_fallback_text(tok));
                } else {
                    break;
                }
            }
            return if raw.is_empty() {
                MathNode::Row(Vec::new())
            } else {
                MathNode::RawFallback(raw)
            };
        }

        self.depth += 1;
        let mut items: Vec<MathNode> = Vec::new();

        while !self.should_stop(stops) {
            let Some(tok) = self.peek() else {
                break;
            };

            match tok {
                Token::Caret | Token::Underscore => {
                    let base = items.pop().unwrap_or_else(|| MathNode::Row(Vec::new()));
                    let attached = self.parse_scripts(base);
                    items.push(attached);
                }
                _ => {
                    if let Some(atom) = self.parse_atom() {
                        // Attach any immediately following `^` or `_` scripts to this atom.
                        let node = if matches!(self.peek(), Some(Token::Caret | Token::Underscore))
                        {
                            self.parse_scripts(atom)
                        } else {
                            atom
                        };
                        items.push(node);
                    }
                }
            }
        }

        self.depth = self.depth.saturating_sub(1);
        collapse_row(items)
    }

    fn parse_scripts(&mut self, mut base: MathNode) -> MathNode {
        let mut sub: Option<MathNode> = None;
        let mut sup: Option<MathNode> = None;

        while let Some(tok) = self.peek() {
            match tok {
                Token::Underscore => {
                    self.next();
                    let arg = self.parse_required_arg();
                    if sub.is_some() {
                        self.warnings
                            .push("duplicate subscript encountered".to_owned());
                        base = combine_scripts(base, sub.take(), sup.take());
                    }
                    sub = Some(arg);
                }
                Token::Caret => {
                    self.next();
                    let arg = self.parse_required_arg();
                    if sup.is_some() {
                        self.warnings
                            .push("duplicate superscript encountered".to_owned());
                        base = combine_scripts(base, sub.take(), sup.take());
                    }
                    sup = Some(arg);
                }
                _ => break,
            }
        }

        combine_scripts(base, sub, sup)
    }

    fn parse_required_arg(&mut self) -> MathNode {
        if self.depth >= MAX_MATH_DEPTH {
            self.truncated = true;
            return MathNode::Row(Vec::new());
        }
        match self.peek() {
            Some(Token::LBrace) => self.parse_braced_group(),
            Some(Token::RBrace) | None => {
                self.warnings
                    .push("missing required LaTeX argument".to_owned());
                MathNode::Row(Vec::new())
            }
            _ => {
                // Unbraced arguments nest too (`\not\not\not...`), so they count toward the
                // depth limit; braced ones are counted by `parse_sequence`.
                self.depth += 1;
                let atom = self.parse_atom();
                self.depth = self.depth.saturating_sub(1);
                atom.unwrap_or_else(|| MathNode::Row(Vec::new()))
            }
        }
    }

    /// Parses an optional `[...]` argument of `\cmd`, if one follows.
    fn parse_optional_arg(&mut self, cmd: &str) -> Option<Box<MathNode>> {
        if !matches!(self.peek(), Some(Token::LBracket)) {
            return None;
        }
        self.next(); // consume '['
        let node = self.parse_sequence(&[StopCondition::RBracket]);
        if matches!(self.peek(), Some(Token::RBracket)) {
            self.next();
        } else {
            self.warnings.push(format!("unclosed '[' in \\{cmd}"));
        }
        Some(Box::new(node))
    }

    /// Consumes a `{...}` argument that is never displayed, such as a label key or color name.
    /// If the closing brace is missing, nothing is consumed: the argument would reach to the
    /// end, and the rest of the formula would disappear without a trace.
    fn skip_braced_arg(&mut self) {
        if !matches!(self.peek(), Some(Token::LBrace)) {
            return;
        }
        // All groups are matched at once, so that many unclosed ones do not each read to the end.
        let tokens = self.tokens;
        let ends = self.group_ends.get_or_insert_with(|| {
            let mut ends = HashMap::new();
            let mut open = Vec::new();
            for (position, token) in tokens.iter().enumerate() {
                match token {
                    Token::LBrace => open.push(position),
                    Token::RBrace => {
                        if let Some(start) = open.pop() {
                            ends.insert(start, position + 1);
                        }
                    }
                    _ => {}
                }
            }
            ends
        });
        match ends.get(&self.pos) {
            Some(end) => self.pos = *end,
            None => self
                .warnings
                .push("unclosed '{' in a hidden argument".to_owned()),
        }
    }

    /// Consumes the `[model]{name}` arguments of `\color` and `\textcolor`.
    fn skip_color_spec(&mut self, cmd: &str) {
        let _ = self.parse_optional_arg(cmd);
        self.skip_braced_arg();
    }

    /// Parses `\underbrace{body}_{label}` or `\overbrace{body}^{label}`. Scripts on a brace are
    /// labels centered on it rather than ordinary sub/superscripts.
    fn parse_brace(&mut self, kind: AccentKind) -> MathNode {
        let brace = MathNode::Accent {
            kind,
            body: Box::new(self.parse_required_arg()),
        };
        match self.parse_scripts(brace) {
            MathNode::Subscript { base, sub } => MathNode::Stacked {
                base,
                over: None,
                under: Some(sub),
            },
            MathNode::Superscript { base, sup } => MathNode::Stacked {
                base,
                over: Some(sup),
                under: None,
            },
            MathNode::SubSuperscript { base, sub, sup } => MathNode::Stacked {
                base,
                over: Some(sup),
                under: Some(sub),
            },
            unlabeled => unlabeled,
        }
    }

    /// Parses the argument of `\tag{...}` (shown in parentheses) or `\tag*{...}` (shown as is).
    fn parse_tag(&mut self) -> MathNode {
        let starred = matches!(self.peek(), Some(Token::Operator(op)) if op == "*");
        if starred {
            self.next();
        }
        let label = if let Some(Token::RawTextArg(raw)) = self.peek() {
            self.next();
            raw.clone()
        } else {
            self.parse_required_arg().render_unicode()
        };
        // Tags are set in text mode, where `$` only switches to math and is not displayed.
        let label = label.replace('$', "");
        MathNode::Tag(if starred || label.is_empty() {
            label
        } else {
            format!("({label})")
        })
    }

    fn parse_braced_group(&mut self) -> MathNode {
        if !matches!(self.peek(), Some(Token::LBrace)) {
            return MathNode::Row(Vec::new());
        }
        self.next(); // consume '{'
        let inner = self.parse_sequence(&[StopCondition::RBrace]);
        if matches!(self.peek(), Some(Token::RBrace)) {
            self.next();
        } else {
            self.warnings.push("unclosed '{' group".to_owned());
        }
        inner
    }

    fn parse_group_as_plain_string(&mut self) -> String {
        if !matches!(self.peek(), Some(Token::LBrace)) {
            return match self.next() {
                Some(tok) => token_fallback_text(tok),
                None => String::new(),
            };
        }
        self.next(); // consume '{'
        let mut out = String::new();
        let mut depth = 1usize;
        while let Some(tok) = self.next() {
            match tok {
                Token::LBrace => {
                    depth += 1;
                    out.push('{');
                }
                Token::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push('}');
                }
                other => out.push_str(&token_fallback_text(other)),
            }
        }
        out
    }

    fn parse_atom(&mut self) -> Option<MathNode> {
        let tok = self.next()?;
        match tok {
            Token::Number(s) => Some(MathNode::Number(s.clone())),
            Token::Ident(s) => Some(MathNode::Identifier(s.clone())),
            Token::Operator(s) => Some(MathNode::Operator(s.clone())),
            Token::LBracket => Some(MathNode::Operator("[".to_owned())),
            Token::RBracket => Some(MathNode::Operator("]".to_owned())),
            Token::LBrace => {
                // Step back so `parse_braced_group` handles the brace cleanly.
                self.pos = self.pos.saturating_sub(1);
                Some(self.parse_braced_group())
            }
            Token::RBrace => {
                self.warnings.push("unexpected '}'".to_owned());
                None
            }
            Token::Ampersand => Some(MathNode::Operator("&".to_owned())),
            Token::DoubleBackslash => Some(MathNode::Space(MathSpace::Quad)),
            Token::RawTextArg(s) => Some(MathNode::Text(s.clone())),
            Token::Caret | Token::Underscore => None,
            Token::Command(cmd) => self.parse_command(cmd),
        }
    }

    fn parse_command(&mut self, cmd: &str) -> Option<MathNode> {
        match cmd {
            // Fractions & binomials
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let numerator = Box::new(self.parse_required_arg());
                let denominator = Box::new(self.parse_required_arg());
                Some(MathNode::Fraction {
                    numerator,
                    denominator,
                })
            }
            "binom" | "dbinom" | "tbinom" => {
                let top = self.parse_required_arg();
                let bottom = self.parse_required_arg();
                Some(MathNode::Matrix {
                    style: MatrixStyle::Paren,
                    rows: vec![vec![top], vec![bottom]],
                })
            }

            // Roots
            "sqrt" => {
                let index = self.parse_optional_arg(cmd);
                let radicand = Box::new(self.parse_required_arg());
                Some(MathNode::Radical { index, radicand })
            }

            // Paired delimiters
            "left" => {
                let left = self.parse_delimiter_token();
                let body = Box::new(self.parse_sequence(&[
                    StopCondition::RightCommand,
                    StopCondition::RBrace,
                    StopCondition::EndEnvironment,
                ]));
                let right = if matches!(self.peek(), Some(Token::Command(c)) if c == "right") {
                    self.next();
                    self.parse_delimiter_token()
                } else {
                    self.warnings
                        .push("missing matching \\right delimiter".to_owned());
                    String::new()
                };
                Some(MathNode::Delimited { left, right, body })
            }
            "right" => {
                let delim = self.parse_delimiter_token();
                self.warnings.push("unmatched \\right delimiter".to_owned());
                if delim.is_empty() {
                    None
                } else {
                    Some(MathNode::Operator(delim))
                }
            }

            // Environments (matrices, cases, aligned)
            "begin" => Some(self.parse_environment()),
            "end" => {
                let env_name = self.parse_group_as_plain_string();
                self.warnings.push(format!("unmatched \\end{{{env_name}}}"));
                None
            }

            // Text / upright labels
            "text" | "textrm" | "textbf" | "textit" | "operatorname" => {
                if let Some(Token::RawTextArg(raw)) = self.peek() {
                    let s = raw.clone();
                    self.next();
                    Some(MathNode::Text(s))
                } else {
                    let arg = self.parse_required_arg();
                    Some(MathNode::Text(arg.render_unicode()))
                }
            }

            // Font styles
            "mathrm" | "rm" => Some(MathNode::Styled {
                style: MathStyle::Roman,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathbf" | "boldsymbol" | "bm" => Some(MathNode::Styled {
                style: MathStyle::Bold,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathit" => Some(MathNode::Styled {
                style: MathStyle::Italic,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathbb" => Some(MathNode::Styled {
                style: MathStyle::Blackboard,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathcal" => Some(MathNode::Styled {
                style: MathStyle::Calligraphic,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathfrak" => Some(MathNode::Styled {
                style: MathStyle::Fraktur,
                body: Box::new(self.parse_required_arg()),
            }),
            "mathtt" => Some(MathNode::Styled {
                style: MathStyle::Monospace,
                body: Box::new(self.parse_required_arg()),
            }),

            // Accents
            "hat" | "widehat" => Some(MathNode::Accent {
                kind: AccentKind::Hat,
                body: Box::new(self.parse_required_arg()),
            }),
            "bar" => Some(MathNode::Accent {
                kind: AccentKind::Bar,
                body: Box::new(self.parse_required_arg()),
            }),
            "overline" => Some(MathNode::Accent {
                kind: AccentKind::Overline,
                body: Box::new(self.parse_required_arg()),
            }),
            "tilde" | "widetilde" => Some(MathNode::Accent {
                kind: AccentKind::Tilde,
                body: Box::new(self.parse_required_arg()),
            }),
            "vec" => Some(MathNode::Accent {
                kind: AccentKind::Vec,
                body: Box::new(self.parse_required_arg()),
            }),
            "dot" => Some(MathNode::Accent {
                kind: AccentKind::Dot,
                body: Box::new(self.parse_required_arg()),
            }),
            "ddot" => Some(MathNode::Accent {
                kind: AccentKind::Ddot,
                body: Box::new(self.parse_required_arg()),
            }),
            "underline" => Some(MathNode::Accent {
                kind: AccentKind::Underline,
                body: Box::new(self.parse_required_arg()),
            }),

            // Frames, stacked labels, and braces
            "boxed" => Some(MathNode::Boxed(Box::new(self.parse_required_arg()))),
            "overset" | "stackrel" => {
                let over = Some(Box::new(self.parse_required_arg()));
                let base = Box::new(self.parse_required_arg());
                Some(MathNode::Stacked {
                    base,
                    over,
                    under: None,
                })
            }
            "underset" => {
                let under = Some(Box::new(self.parse_required_arg()));
                let base = Box::new(self.parse_required_arg());
                Some(MathNode::Stacked {
                    base,
                    over: None,
                    under,
                })
            }
            "overbrace" => Some(self.parse_brace(AccentKind::Overbrace)),
            "underbrace" => Some(self.parse_brace(AccentKind::Underbrace)),

            // Negation, applied to the next symbol. A space in between only moves the slash.
            "not" => {
                while matches!(self.peek(), Some(Token::Command(c)) if is_space_command(c)) {
                    self.next();
                }
                Some(negate(self.parse_required_arg()))
            }

            // Strikes and colors have no Unicode equivalent, so the body passes through. Struck
            // symbols are negated, though: `a \cancel{=} b` must not read `a = b`.
            "cancel" | "bcancel" | "xcancel" => {
                let body = self.parse_required_arg();
                Some(if body.is_spaced_operator() || holds_only_symbols(&body) {
                    negate(body)
                } else {
                    body
                })
            }
            "textcolor" => {
                self.skip_color_spec(cmd);
                Some(self.parse_required_arg())
            }
            // `\color{red}` switches the color of whatever follows, braced or not.
            "color" => {
                self.skip_color_spec(cmd);
                None
            }

            // Equation numbering
            "tag" => Some(self.parse_tag()),
            "label" => {
                self.skip_braced_arg();
                None
            }

            // Punctuation colon: `f \colon A \to B` reads `f: A → B`.
            "colon" => Some(MathNode::Row(vec![
                MathNode::Operator(":".to_owned()),
                MathNode::Space(MathSpace::Thin),
            ])),

            // Spacing commands
            "!" => Some(MathNode::Space(MathSpace::Negative)),
            "," => Some(MathNode::Space(MathSpace::Thin)),
            ":" | ";" => Some(MathNode::Space(MathSpace::Medium)),
            " " => Some(MathNode::Space(MathSpace::Thick)),
            "quad" => Some(MathNode::Space(MathSpace::Quad)),
            "qquad" => Some(MathNode::Space(MathSpace::QQuad)),

            // Display/sizing hints (no visual node needed)
            "limits" | "nolimits" | "displaystyle" | "textstyle" | "scriptstyle"
            | "scriptscriptstyle" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
            | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" | "bigm" | "Bigm" | "biggm"
            | "Biggm" | "middle" | "notag" | "nonumber" => None,

            // Escaped literal characters
            "$" => Some(MathNode::Text("$".to_owned())),
            "%" => Some(MathNode::Text("%".to_owned())),
            "&" => Some(MathNode::Text("&".to_owned())),
            "#" => Some(MathNode::Text("#".to_owned())),
            "_" => Some(MathNode::Text("_".to_owned())),
            "{" => Some(MathNode::Operator("{".to_owned())),
            "}" => Some(MathNode::Operator("}".to_owned())),
            "|" => Some(MathNode::Operator("‖".to_owned())),

            // Named lookup tables for Greek letters, calculus/logic/set operators, and functions.
            other => {
                if let Some(greek) = lookup_greek(other) {
                    Some(MathNode::Identifier(greek.to_owned()))
                } else if let Some(sym) = lookup_operator_symbol(other) {
                    Some(MathNode::Operator(sym.to_owned()))
                } else if is_named_function(other) {
                    Some(MathNode::Operator(other.to_owned()))
                } else if let Some(arrow) = lookup_extensible_arrow(other) {
                    let under = self.parse_optional_arg(other);
                    let over = Some(Box::new(self.parse_required_arg()));
                    Some(MathNode::Stacked {
                        base: Box::new(MathNode::Operator(arrow.to_owned())),
                        over,
                        under,
                    })
                } else {
                    Some(MathNode::RawFallback(format!("\\{other}")))
                }
            }
        }
    }

    fn parse_delimiter_token(&mut self) -> String {
        let Some(tok) = self.next() else {
            return String::new();
        };
        match tok {
            Token::Operator(op) => op.clone(),
            Token::LBracket => "[".to_owned(),
            Token::RBracket => "]".to_owned(),
            Token::Ident(s) if s == "." => String::new(),
            Token::Ident(s) => s.clone(),
            Token::Command(c) => match c.as_str() {
                "{" => "{".to_owned(),
                "}" => "}".to_owned(),
                "|" => "‖".to_owned(),
                other => lookup_operator_symbol(other)
                    .map_or_else(|| format!("\\{other}"), str::to_owned),
            },
            other => token_fallback_text(other),
        }
    }

    fn parse_environment(&mut self) -> MathNode {
        let env_name = self.parse_group_as_plain_string();
        let style = match env_name.trim() {
            "pmatrix" | "smallmatrix" => MatrixStyle::Paren,
            "bmatrix" => MatrixStyle::Bracket,
            "Bmatrix" => MatrixStyle::Brace,
            "vmatrix" => MatrixStyle::Pipe,
            "Vmatrix" => MatrixStyle::DoublePipe,
            "cases" | "dcases" => MatrixStyle::Cases,
            "aligned" | "align" | "align*" | "gather" | "gathered" | "split" => {
                MatrixStyle::Aligned
            }
            "array" => {
                // Consume optional column specification group e.g. `{cc}`.
                if matches!(self.peek(), Some(Token::LBrace)) {
                    let _ = self.parse_group_as_plain_string();
                }
                MatrixStyle::Plain
            }
            _ => MatrixStyle::Plain,
        };

        if self.depth >= MAX_MATH_DEPTH {
            self.truncated = true;
            self.warnings.push(format!(
                "environment \\begin{{{env_name}}} exceeded max nesting depth"
            ));
            return MathNode::RawFallback(format!("\\begin{{{env_name}}}"));
        }

        self.depth += 1;
        let mut rows: Vec<Vec<MathNode>> = Vec::new();
        let mut current_row: Vec<MathNode> = Vec::new();
        let mut cell_count = 0usize;

        while self.peek().is_some() {
            if matches!(self.peek(), Some(Token::Command(c)) if c == "end") {
                self.next();
                let end_name = self.parse_group_as_plain_string();
                if end_name.trim() != env_name.trim() {
                    self.warnings.push(format!(
                        "mismatched environment end: expected {env_name}, got {end_name}"
                    ));
                }
                break;
            }

            if cell_count >= MAX_MATRIX_CELLS {
                self.truncated = true;
                self.warnings.push(format!(
                    "matrix exceeded {MAX_MATRIX_CELLS} cells and was truncated"
                ));
                // Skip to `\end{...}` or EOF.
                while let Some(tok) = self.next() {
                    if matches!(tok, Token::Command(c) if c == "end") {
                        let _ = self.parse_group_as_plain_string();
                        break;
                    }
                }
                break;
            }

            let cell =
                self.parse_sequence(&[StopCondition::MatrixSep, StopCondition::EndEnvironment]);
            current_row.push(cell);
            cell_count += 1;

            match self.peek() {
                Some(Token::Ampersand) => {
                    self.next();
                }
                Some(Token::DoubleBackslash) => {
                    self.next();
                    // Optional row spacing argument like `\\[4pt]`
                    if matches!(self.peek(), Some(Token::LBracket)) {
                        self.next();
                        while let Some(t) = self.next() {
                            if matches!(t, Token::RBracket) {
                                break;
                            }
                        }
                    }
                    rows.push(std::mem::take(&mut current_row));
                }
                Some(Token::Command(c)) if c == "end" => {}
                None => {
                    self.warnings
                        .push(format!("unclosed \\begin{{{env_name}}} environment"));
                    break;
                }
                _ => {
                    // Safety valve: guarantee forward progress on unexpected tokens.
                    self.next();
                }
            }
        }

        if !current_row.is_empty() && !(current_row.len() == 1 && current_row[0].is_empty()) {
            rows.push(current_row);
        }

        self.depth = self.depth.saturating_sub(1);
        MathNode::Matrix { style, rows }
    }
}

fn collapse_row(mut items: Vec<MathNode>) -> MathNode {
    if items.len() == 1
        && let Some(only) = items.pop()
    {
        return only;
    }
    MathNode::Row(items)
}

fn combine_scripts(base: MathNode, sub: Option<MathNode>, sup: Option<MathNode>) -> MathNode {
    match (sub, sup) {
        (Some(sub), Some(sup)) => MathNode::SubSuperscript {
            base: Box::new(base),
            sub: Box::new(sub),
            sup: Box::new(sup),
        },
        (Some(sub), None) => MathNode::Subscript {
            base: Box::new(base),
            sub: Box::new(sub),
        },
        (None, Some(sup)) => MathNode::Superscript {
            base: Box::new(base),
            sup: Box::new(sup),
        },
        (None, None) => base,
    }
}

/// Combining long solidus overlay, which strikes through the preceding character.
const COMBINING_SLASH: char = '\u{0338}';

fn is_space_command(cmd: &str) -> bool {
    matches!(cmd, "!" | "," | ":" | ";" | " " | "quad" | "qquad")
}

/// Applies `\not` to `node`. As in TeX, only the first symbol of a group is struck. In front of
/// anything that has no such symbol the command stays visible: without it, the formula would state
/// the opposite.
fn negate(mut node: MathNode) -> MathNode {
    if strike_first_symbol(&mut node) {
        return node;
    }
    let command = MathNode::RawFallback(r"\not".to_owned());
    match node {
        node if node.is_empty() => command,
        MathNode::Row(mut items) => {
            items.insert(0, command);
            MathNode::Row(items)
        }
        node => MathNode::Row(vec![command, node]),
    }
}

/// Whether `node` has only operators and relations such as `⊥`, with or without space around
/// them. Letters, numbers, brackets and named functions such as `sin` are none.
fn holds_only_symbols(node: &MathNode) -> bool {
    match node {
        MathNode::Operator(symbol) => !symbol
            .chars()
            .any(|c| c.is_alphanumeric() || "()[]{},;.".contains(c)),
        MathNode::Row(items) => {
            let mut shown = items
                .iter()
                .filter(|item| !matches!(item, MathNode::Space(_)))
                .peekable();
            shown.peek().is_some() && shown.all(holds_only_symbols)
        }
        MathNode::Styled { body: inner, .. }
        | MathNode::Stacked { base: inner, .. }
        | MathNode::Subscript { base: inner, .. }
        | MathNode::Superscript { base: inner, .. }
        | MathNode::SubSuperscript { base: inner, .. } => holds_only_symbols(inner),
        _ => false,
    }
}

/// Strikes the first symbol of `node` in place. Returns `false` if it does not start with one.
fn strike_first_symbol(node: &mut MathNode) -> bool {
    match node {
        MathNode::Operator(symbol)
        | MathNode::Identifier(symbol)
        | MathNode::Number(symbol)
        | MathNode::Text(symbol) => {
            let symbol_start = symbol.len() - symbol.trim_start().len();
            let struck = negate_symbol(&symbol[symbol_start..]);
            symbol.replace_range(symbol_start.., &struck);
            !struck.is_empty()
        }
        MathNode::Row(items) => items
            .iter_mut()
            .find(|item| !matches!(item, MathNode::Space(_)))
            .is_some_and(strike_first_symbol),
        MathNode::Styled { body: inner, .. }
        | MathNode::Stacked { base: inner, .. }
        | MathNode::Subscript { base: inner, .. }
        | MathNode::Superscript { base: inner, .. }
        | MathNode::SubSuperscript { base: inner, .. } => strike_first_symbol(inner),
        _ => false,
    }
}

/// Strikes the first character of `symbol`, using the precomposed Unicode character where one
/// exists because fonts draw it better than a combining overlay.
fn negate_symbol(symbol: &str) -> String {
    let mut chars = symbol.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let rest = chars.as_str();
    let precomposed = match first {
        '=' => '≠',
        '<' => '≮',
        '>' => '≯',
        '≤' => '≰',
        '≥' => '≱',
        '∈' => '∉',
        '∋' => '∌',
        '∃' => '∄',
        '∣' | '|' => '∤',
        '∥' | '‖' => '∦',
        '∼' => '≁',
        '≃' => '≄',
        '≅' => '≇',
        '≈' => '≉',
        '≡' => '≢',
        '≺' => '⊀',
        '≻' => '⊁',
        '⊂' => '⊄',
        '⊃' => '⊅',
        '⊆' => '⊈',
        '⊇' => '⊉',
        '⊢' => '⊬',
        '⊨' => '⊭',
        '→' => '↛',
        '←' => '↚',
        '↔' => '↮',
        '⇒' => '⇏',
        '⇐' => '⇍',
        '⇔' => '⇎',
        _ => return format!("{first}{COMBINING_SLASH}{rest}"),
    };
    format!("{precomposed}{rest}")
}

fn token_fallback_text(tok: &Token) -> String {
    match tok {
        Token::Command(c) => format!("\\{c}"),
        Token::Number(s) | Token::Ident(s) | Token::Operator(s) | Token::RawTextArg(s) => s.clone(),
        Token::LBrace => "{".to_owned(),
        Token::RBrace => "}".to_owned(),
        Token::LBracket => "[".to_owned(),
        Token::RBracket => "]".to_owned(),
        Token::Caret => "^".to_owned(),
        Token::Underscore => "_".to_owned(),
        Token::Ampersand => "&".to_owned(),
        Token::DoubleBackslash => "\\\\".to_owned(),
    }
}

fn lookup_greek(cmd: &str) -> Option<&'static str> {
    match cmd {
        // Lowercase Greek
        "alpha" => Some("α"),
        "beta" => Some("β"),
        "gamma" => Some("γ"),
        "delta" => Some("δ"),
        "epsilon" => Some("ϵ"),
        "varepsilon" => Some("ε"),
        "zeta" => Some("ζ"),
        "eta" => Some("η"),
        "theta" => Some("θ"),
        "vartheta" => Some("ϑ"),
        "iota" => Some("ι"),
        "kappa" => Some("κ"),
        "lambda" => Some("λ"),
        "mu" => Some("μ"),
        "nu" => Some("ν"),
        "xi" => Some("ξ"),
        "omicron" => Some("ο"),
        "pi" => Some("π"),
        "varpi" => Some("ϖ"),
        "rho" => Some("ρ"),
        "varrho" => Some("ϱ"),
        "sigma" => Some("σ"),
        "varsigma" => Some("ς"),
        "tau" => Some("τ"),
        "upsilon" => Some("υ"),
        "phi" => Some("ϕ"),
        "varphi" => Some("φ"),
        "chi" => Some("χ"),
        "psi" => Some("ψ"),
        "omega" => Some("ω"),
        // Uppercase Greek
        "Alpha" => Some("Α"),
        "Beta" => Some("Β"),
        "Gamma" => Some("Γ"),
        "Delta" => Some("Δ"),
        "Epsilon" => Some("Ε"),
        "Zeta" => Some("Ζ"),
        "Eta" => Some("Η"),
        "Theta" => Some("Θ"),
        "Iota" => Some("Ι"),
        "Kappa" => Some("Κ"),
        "Lambda" => Some("Λ"),
        "Mu" => Some("Μ"),
        "Nu" => Some("Ν"),
        "Xi" => Some("Ξ"),
        "Omicron" => Some("Ο"),
        "Pi" => Some("Π"),
        "Rho" => Some("Ρ"),
        "Sigma" => Some("Σ"),
        "Tau" => Some("Τ"),
        "Upsilon" => Some("Υ"),
        "Phi" => Some("Φ"),
        "Chi" => Some("Χ"),
        "Psi" => Some("Ψ"),
        "Omega" => Some("Ω"),
        _ => None,
    }
}

/// Arrows that stretch to fit a label: `\xrightarrow[under]{over}`.
fn lookup_extensible_arrow(cmd: &str) -> Option<&'static str> {
    match cmd {
        "xrightarrow" => Some("→"),
        "xleftarrow" => Some("←"),
        "xleftrightarrow" => Some("↔"),
        "xRightarrow" => Some("⇒"),
        "xLeftarrow" => Some("⇐"),
        "xLeftrightarrow" => Some("⇔"),
        "xmapsto" => Some("↦"),
        "xhookrightarrow" => Some("↪"),
        "xhookleftarrow" => Some("↩"),
        "xrightleftharpoons" => Some("⇌"),
        _ => None,
    }
}

fn lookup_operator_symbol(cmd: &str) -> Option<&'static str> {
    match cmd {
        // Calculus & big operators
        "sum" => Some("∑"),
        "prod" => Some("∏"),
        "coprod" => Some("∐"),
        "int" => Some("∫"),
        "iint" => Some("∬"),
        "iiint" => Some("∭"),
        "oint" => Some("∮"),
        "bigcup" => Some("⋃"),
        "bigcap" => Some("⋂"),
        "bigoplus" => Some("⨁"),
        "bigotimes" => Some("⨂"),
        "bigodot" => Some("⨀"),
        "biguplus" => Some("⨄"),
        "bigsqcup" => Some("⨆"),
        "bigvee" => Some("⋁"),
        "bigwedge" => Some("⋀"),
        "partial" => Some("∂"),
        "nabla" => Some("∇"),
        "infty" => Some("∞"),

        // Relations & comparisons
        "approx" => Some("≈"),
        "sim" => Some("∼"),
        "simeq" => Some("≃"),
        "cong" => Some("≅"),
        "equiv" => Some("≡"),
        "propto" => Some("∝"),
        "le" | "leq" | "leqslant" => Some("≤"),
        "ge" | "geq" | "geqslant" => Some("≥"),
        "ll" => Some("≪"),
        "gg" => Some("≫"),
        "ne" | "neq" => Some("≠"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "leqq" => Some("≦"),
        "geqq" => Some("≧"),
        "lneq" => Some("⪇"),
        "gneq" => Some("⪈"),
        "lneqq" => Some("≨"),
        "gneqq" => Some("≩"),
        "nless" => Some("≮"),
        "ngtr" => Some("≯"),
        "nleq" | "nleqslant" => Some("≰"),
        "ngeq" | "ngeqslant" => Some("≱"),
        "lesssim" => Some("≲"),
        "gtrsim" => Some("≳"),
        "lessgtr" => Some("≶"),
        "gtrless" => Some("≷"),
        "prec" => Some("≺"),
        "succ" => Some("≻"),
        "preceq" => Some("⪯"),
        "succeq" => Some("⪰"),
        "nprec" => Some("⊀"),
        "nsucc" => Some("⊁"),
        "nsim" => Some("≁"),
        "ncong" => Some("≇"),
        "approxeq" => Some("≊"),
        "backsim" => Some("∽"),
        "asymp" => Some("≍"),
        "doteq" => Some("≐"),
        "triangleq" => Some("≜"),
        "coloneqq" | "coloneq" => Some("≔"),
        "eqqcolon" | "eqcolon" => Some("≕"),
        "mid" => Some("∣"),
        "nmid" => Some("∤"),
        "nparallel" => Some("∦"),
        "bowtie" => Some("⋈"),

        // Arithmetic & binary operators
        "pm" => Some("±"),
        "mp" => Some("∓"),
        "times" => Some("×"),
        "div" => Some("÷"),
        "cdot" => Some("·"),
        "cdots" => Some("⋯"),
        "ldots" | "dots" => Some("…"),
        "vdots" => Some("⋮"),
        "ddots" => Some("⋱"),
        "circ" => Some("∘"),
        "bullet" => Some("•"),
        "star" => Some("⋆"),
        "ast" => Some("∗"),
        "oplus" => Some("⊕"),
        "otimes" => Some("⊗"),
        "odot" => Some("⊙"),
        "ominus" => Some("⊖"),
        "oslash" => Some("⊘"),
        "boxplus" => Some("⊞"),
        "boxminus" => Some("⊟"),
        "boxtimes" => Some("⊠"),
        "boxdot" => Some("⊡"),
        "uplus" => Some("⊎"),
        "sqcup" => Some("⊔"),
        "sqcap" => Some("⊓"),
        "amalg" => Some("⨿"),
        "wr" => Some("≀"),
        "ltimes" => Some("⋉"),
        "rtimes" => Some("⋊"),
        "diamond" => Some("⋄"),
        "dagger" | "dag" => Some("†"),
        "ddagger" | "ddag" => Some("‡"),
        "dotsb" | "dotsm" | "dotsi" => Some("⋯"),
        "dotsc" | "dotso" => Some("…"),

        // Arrows
        "rightarrow" | "to" => Some("→"),
        "leftarrow" | "gets" => Some("←"),
        "leftrightarrow" => Some("↔"),
        "Rightarrow" | "implies" => Some("⇒"),
        "Leftarrow" => Some("⇐"),
        "Leftrightarrow" | "iff" => Some("⇔"),
        "mapsto" => Some("↦"),
        "uparrow" => Some("↑"),
        "downarrow" => Some("↓"),
        "nearrow" => Some("↗"),
        "searrow" => Some("↘"),
        "longrightarrow" => Some("⟶"),
        "longleftarrow" => Some("⟵"),
        "longleftrightarrow" => Some("⟷"),
        "Longrightarrow" => Some("⟹"),
        "Longleftarrow" => Some("⟸"),
        "Longleftrightarrow" => Some("⟺"),
        "longmapsto" => Some("⟼"),
        "impliedby" => Some("⇐"),
        "updownarrow" => Some("↕"),
        "Uparrow" => Some("⇑"),
        "Downarrow" => Some("⇓"),
        "Updownarrow" => Some("⇕"),
        "nwarrow" => Some("↖"),
        "swarrow" => Some("↙"),
        "hookrightarrow" => Some("↪"),
        "hookleftarrow" => Some("↩"),
        "twoheadrightarrow" => Some("↠"),
        "twoheadleftarrow" => Some("↞"),
        "rightarrowtail" => Some("↣"),
        "leftarrowtail" => Some("↢"),
        "rightsquigarrow" | "leadsto" => Some("⇝"),
        "rightharpoonup" => Some("⇀"),
        "rightharpoondown" => Some("⇁"),
        "leftharpoonup" => Some("↼"),
        "leftharpoondown" => Some("↽"),
        "rightleftharpoons" => Some("⇌"),
        "leftrightharpoons" => Some("⇋"),
        "rightleftarrows" => Some("⇄"),
        "leftrightarrows" => Some("⇆"),
        "rightrightarrows" => Some("⇉"),
        "leftleftarrows" => Some("⇇"),
        "nrightarrow" => Some("↛"),
        "nleftarrow" => Some("↚"),
        "nleftrightarrow" => Some("↮"),
        "nRightarrow" => Some("⇏"),
        "nLeftarrow" => Some("⇍"),
        "nLeftrightarrow" => Some("⇎"),
        "Rrightarrow" => Some("⇛"),
        "Lleftarrow" => Some("⇚"),

        // Logic & quantifiers
        "forall" => Some("∀"),
        "exists" => Some("∃"),
        "nexists" => Some("∄"),
        "neg" | "lnot" => Some("¬"),
        "land" | "wedge" => Some("∧"),
        "lor" | "vee" => Some("∨"),
        "top" => Some("⊤"),
        "bot" | "perp" => Some("⊥"),
        "vdash" => Some("⊢"),
        "models" | "vDash" => Some("⊨"),
        "dashv" => Some("⊣"),
        "Vdash" => Some("⊩"),
        "nvdash" => Some("⊬"),
        "nvDash" => Some("⊭"),
        "therefore" => Some("∴"),
        "because" => Some("∵"),

        // Set theory
        "in" => Some("∈"),
        "notin" => Some("∉"),
        "ni" | "owns" => Some("∋"),
        "subset" => Some("⊂"),
        "supset" => Some("⊃"),
        "subseteq" => Some("⊆"),
        "supseteq" => Some("⊇"),
        "nsubseteq" => Some("⊈"),
        "nsupseteq" => Some("⊉"),
        "subsetneq" => Some("⊊"),
        "supsetneq" => Some("⊋"),
        "sqsubset" => Some("⊏"),
        "sqsupset" => Some("⊐"),
        "sqsubseteq" => Some("⊑"),
        "sqsupseteq" => Some("⊒"),
        "vartriangleleft" => Some("⊲"),
        "vartriangleright" => Some("⊳"),
        "trianglelefteq" => Some("⊴"),
        "trianglerighteq" => Some("⊵"),
        "complement" => Some("∁"),
        "cup" => Some("∪"),
        "cap" => Some("∩"),
        "emptyset" | "varnothing" => Some("∅"),
        "setminus" | "smallsetminus" | "backslash" => Some("∖"),

        // Misc math symbols & delimiters
        "hbar" | "hslash" => Some("ℏ"),
        "ell" => Some("ℓ"),
        "Re" => Some("ℜ"),
        "Im" => Some("ℑ"),
        "wp" => Some("℘"),
        "aleph" => Some("ℵ"),
        "angle" => Some("∠"),
        "triangle" => Some("△"),
        "triangleleft" => Some("◁"),
        "triangleright" => Some("▷"),
        "square" | "Box" => Some("□"),
        "blacksquare" => Some("■"),
        "lozenge" => Some("◊"),
        "checkmark" => Some("✓"),
        "bigstar" => Some("★"),
        "clubsuit" => Some("♣"),
        "diamondsuit" => Some("♢"),
        "heartsuit" => Some("♡"),
        "spadesuit" => Some("♠"),
        "flat" => Some("♭"),
        "natural" => Some("♮"),
        "sharp" => Some("♯"),
        "measuredangle" => Some("∡"),
        "surd" => Some("√"),
        "imath" => Some("ı"),
        "jmath" => Some("ȷ"),
        "beth" => Some("ℶ"),
        "gimel" => Some("ℷ"),
        "mho" => Some("℧"),
        "parallel" => Some("∥"),
        "degree" => Some("°"),
        "prime" => Some("′"),
        "langle" => Some("⟨"),
        "rangle" => Some("⟩"),
        "lfloor" => Some("⌊"),
        "rfloor" => Some("⌋"),
        "lceil" => Some("⌈"),
        "rceil" => Some("⌉"),
        "lbrace" => Some("{"),
        "rbrace" => Some("}"),
        "lbrack" => Some("["),
        "rbrack" => Some("]"),
        "vert" | "lvert" | "rvert" => Some("|"),
        "Vert" | "lVert" | "rVert" => Some("‖"),
        _ => None,
    }
}

fn is_named_function(cmd: &str) -> bool {
    matches!(
        cmd,
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "log"
            | "ln"
            | "exp"
            | "lim"
            | "limsup"
            | "liminf"
            | "sup"
            | "inf"
            | "max"
            | "min"
            | "arg"
            | "det"
            | "dim"
            | "gcd"
            | "hom"
            | "ker"
            | "deg"
            | "Pr"
            | "mod"
            | "bmod"
            | "pmod"
    )
}
