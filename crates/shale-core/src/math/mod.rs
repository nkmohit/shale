//! Pure-Rust, zero-external-dependency LaTeX math lexer, parser, AST, and Unicode renderer.
//!
//! Designed for native GPU layout in GPUI and crisp Unicode/ASCII text fallback without
//! embedding WebView, KaTeX, or MathJax runtimes.
//!
//! Features:
//! - Inline `$...$` detection that is safe against escaped `\$` and currency strings
//!   such as `$100` or `$50 and $100`.
//! - Display `$$...$$` and `\[...\]` detection.
//! - Structured [`MathNode`] AST supporting superscripts (`^`), subscripts (`_`),
//!   fractions (`\frac{a}{b}`), roots (`\sqrt{x}`, `\sqrt[n]{x}`), Greek letters
//!   (`\alpha`..`\Omega`), calculus/logic/set operators (`\sum`, `\int`, `\prod`,
//!   `\infty`, `\approx`, `\le`, `\ge`, `\ne`, `\rightarrow`, `\forall`, `\exists`,
//!   `\in`, `\partial`, `\nabla`, and more), accents, delimiters (`\left...\right`),
//!   styled text (`\mathbb`, `\text`, `\mathrm`), and matrices
//!   (`\begin{pmatrix}...\end{pmatrix}`, `bmatrix`, `Bmatrix`, `vmatrix`, `Vmatrix`,
//!   `matrix`, `cases`, `aligned`).
//! - Strict input, token, nesting-depth, and matrix-cell bounds with zero panics on
//!   malformed or adversarial input.

mod ast;
mod lexer;
mod parser;
mod unicode;

pub use ast::{
    AccentKind, MAX_MATH_DEPTH, MAX_MATH_INPUT_BYTES, MAX_MATH_TOKENS, MAX_MATRIX_CELLS, MathNode,
    MathSegment, MathSpace, MathSpan, MathStyle, MatrixStyle, ParsedMath,
};
pub use lexer::{find_math_spans, split_inline_math};

use lexer::{floor_char_boundary, tokenize, unescape_dollar_text};
use parser::Parser;

/// Renders prose containing inline/display LaTeX math into crisp Unicode text,
/// unescaping `\$` to literal `$` outside math while leaving currency strings untouched.
#[must_use]
pub fn render_inline_math_unicode(text: &str) -> String {
    let segments = split_inline_math(text);
    let mut out = String::with_capacity(text.len());
    for seg in segments {
        match seg {
            MathSegment::Text(t) => out.push_str(&unescape_dollar_text(&t)),
            MathSegment::InlineMath { parsed, .. } | MathSegment::DisplayMath { parsed, .. } => {
                out.push_str(&parsed.render_unicode());
            }
        }
    }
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
    };

    let ast = parser.parse_root();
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
