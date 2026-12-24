//! Tables of LaTeX commands and the symbols they stand for.

use super::ast::MathNode;
use super::lexer::Token;

/// Combining long solidus overlay, which strikes through the preceding character.
pub(super) const COMBINING_SLASH: char = '\u{0338}';

pub(super) fn is_space_command(cmd: &str) -> bool {
    matches!(cmd, "!" | "," | ":" | ";" | " " | "quad" | "qquad")
}

/// Applies `\not` to `node`. As in TeX, only the first symbol of a group is struck. In front of
/// anything that has no such symbol the command stays visible: without it, the formula would state
/// the opposite.
pub(super) fn negate(mut node: MathNode) -> MathNode {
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
pub(super) fn holds_only_symbols(node: &MathNode) -> bool {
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

pub(super) fn token_fallback_text(tok: &Token) -> String {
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

pub(super) fn lookup_greek(cmd: &str) -> Option<&'static str> {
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
pub(super) fn lookup_extensible_arrow(cmd: &str) -> Option<&'static str> {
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

pub(super) fn lookup_operator_symbol(cmd: &str) -> Option<&'static str> {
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

pub(super) fn is_named_function(cmd: &str) -> bool {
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
