//! Depth-bounded, zero-panic recursive-descent LaTeX math parser.

use super::ast::{
    AccentKind, MAX_MATH_DEPTH, MAX_MATRIX_CELLS, MathNode, MathSpace, MathStyle, MatrixStyle,
};
use super::lexer::Token;

// ---------------------------------------------------------------------------
// Recursive-Descent Parser (Depth-Bounded, Zero-Panic)
// ---------------------------------------------------------------------------

pub(super) struct Parser<'a> {
    pub(super) tokens: &'a [Token],
    pub(super) pos: usize,
    pub(super) depth: usize,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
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

    pub(super) fn parse_root(&mut self) -> MathNode {
        self.parse_sequence(&[])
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
            _ => self
                .parse_atom()
                .unwrap_or_else(|| MathNode::Row(Vec::new())),
        }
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
                let index = if matches!(self.peek(), Some(Token::LBracket)) {
                    self.next(); // consume '['
                    let idx_node = self.parse_sequence(&[StopCondition::RBracket]);
                    if matches!(self.peek(), Some(Token::RBracket)) {
                        self.next();
                    } else {
                        self.warnings.push("unclosed '[' in \\sqrt".to_owned());
                    }
                    Some(Box::new(idx_node))
                } else {
                    None
                };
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
            | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" | "notag" | "nonumber" => None,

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
                "{" | "lbrace" => "{".to_owned(),
                "}" | "rbrace" => "}".to_owned(),
                "|" | "Vert" => "‖".to_owned(),
                "vert" => "|".to_owned(),
                "langle" => "⟨".to_owned(),
                "rangle" => "⟩".to_owned(),
                "lfloor" => "⌊".to_owned(),
                "rfloor" => "⌋".to_owned(),
                "lceil" => "⌈".to_owned(),
                "rceil" => "⌉".to_owned(),
                _ => format!("\\{c}"),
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
        "models" => Some("⊨"),
        "therefore" => Some("∴"),
        "because" => Some("∵"),

        // Set theory
        "in" => Some("∈"),
        "notin" => Some("∉"),
        "ni" => Some("∋"),
        "subset" => Some("⊂"),
        "supset" => Some("⊃"),
        "subseteq" => Some("⊆"),
        "supseteq" => Some("⊇"),
        "cup" => Some("∪"),
        "cap" => Some("∩"),
        "emptyset" | "varnothing" => Some("∅"),
        "setminus" => Some("∖"),

        // Misc math symbols & delimiters
        "hbar" => Some("ℏ"),
        "ell" => Some("ℓ"),
        "Re" => Some("ℜ"),
        "Im" => Some("ℑ"),
        "wp" => Some("℘"),
        "aleph" => Some("ℵ"),
        "angle" => Some("∠"),
        "triangle" => Some("△"),
        "parallel" => Some("∥"),
        "degree" => Some("°"),
        "prime" => Some("′"),
        "langle" => Some("⟨"),
        "rangle" => Some("⟩"),
        "lfloor" => Some("⌊"),
        "rfloor" => Some("⌋"),
        "lceil" => Some("⌈"),
        "rceil" => Some("⌉"),
        "vert" => Some("|"),
        "Vert" => Some("‖"),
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
