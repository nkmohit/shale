//! Renders a `MathNode` tree as one line of Unicode text.

use super::ast::{AccentKind, MathNode, MathSpace, MathStyle, MatrixStyle};
use super::symbols::COMBINING_SLASH;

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
