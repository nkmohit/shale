//! The parsed form of a formula, the spans of formulas in a text, and the limits on input size.

use serde::{Deserialize, Serialize};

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
