//! Turns tokens into a `MathNode` tree, within the limits on depth and matrix cells.

use std::collections::HashMap;

use super::ast::{
    AccentKind, MAX_MATH_DEPTH, MAX_MATRIX_CELLS, MathNode, MathSpace, MathStyle, MatrixStyle,
};
use super::lexer::Token;
use super::symbols::{
    holds_only_symbols, is_named_function, is_space_command, lookup_extensible_arrow, lookup_greek,
    lookup_operator_symbol, negate, token_fallback_text,
};

// ---------------------------------------------------------------------------
// Recursive-Descent Parser (Depth-Bounded, Zero-Panic)
// ---------------------------------------------------------------------------

pub(super) struct Parser<'a> {
    pub(super) tokens: &'a [Token],
    pub(super) pos: usize,
    pub(super) depth: usize,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
    /// For each `{` that is closed, the position after its `}`. Filled on first use.
    pub(super) group_ends: Option<HashMap<usize, usize>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StopCondition {
    RBrace,
    RBracket,
    RightCommand,
    EndEnvironment,
    MatrixSep,
}

impl<'a> Parser<'a> {
    pub(super) fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    pub(super) fn next(&mut self) -> Option<&'a Token> {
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

    pub(super) fn parse_sequence(&mut self, stops: &[StopCondition]) -> MathNode {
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
