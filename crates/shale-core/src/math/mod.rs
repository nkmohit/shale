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

mod ast;
mod lexer;
mod parser;
mod spans;
mod symbols;
mod unicode;

pub use ast::{
    AccentKind, MAX_MATH_DEPTH, MAX_MATH_INPUT_BYTES, MAX_MATH_TOKENS, MAX_MATRIX_CELLS, MathNode,
    MathSegment, MathSpace, MathSpan, MathStyle, MatrixStyle, ParsedMath,
};
use lexer::tokenize;
use parser::Parser;
use spans::{
    escape_html, escape_markdown, floor_char_boundary, push_prose, scan_math_and_code,
    starts_html_block, starts_markdown_construct,
};
pub use spans::{find_math_spans, math_source_without_quote_markers, split_inline_math};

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
