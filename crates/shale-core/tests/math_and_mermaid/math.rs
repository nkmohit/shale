use super::*;

// ===========================================================================
// LaTeX Math Tests (1..=14)
// ===========================================================================

#[test]
fn math_inline_and_display_delimiters() {
    let text = r"Inline $E = mc^2$ and display $$a^2 + b^2 = c^2$$ plus \[\frac{1}{2}\].";
    let segments = split_inline_math(text);
    assert_eq!(segments.len(), 7);
    assert!(matches!(&segments[0], MathSegment::Text(t) if t == "Inline "));
    assert!(matches!(&segments[1], MathSegment::InlineMath { raw, .. } if raw == "E = mc^2"));
    assert!(matches!(&segments[2], MathSegment::Text(t) if t == " and display "));
    assert!(
        matches!(&segments[3], MathSegment::DisplayMath { raw, .. } if raw == "a^2 + b^2 = c^2")
    );
    assert!(matches!(&segments[4], MathSegment::Text(t) if t == " plus "));
    assert!(matches!(&segments[5], MathSegment::DisplayMath { raw, .. } if raw == r"\frac{1}{2}"));
    assert!(matches!(&segments[6], MathSegment::Text(t) if t == "."));
}

#[test]
fn math_currency_and_escaped_dollar_safety() {
    let currency_only_cases = [
        "Total cost is $100 today.",
        "Tickets cost between $50 and $100 per seat.",
        "Price range $50-$100 or ($50) and ($100).",
        "Sum: $10 + $20 = $30 total.",
        "Budget is $50, saves $100, net $50!",
        r"Escaped \$x^2\$ must never open math.",
        "Backtick code `$x^2 + y^2$` stays literal.",
        "Loose $ 50 and $ 100 with spaces.",
    ];

    for case in currency_only_cases {
        let spans = find_math_spans(case);
        assert!(
            spans.is_empty(),
            "expected zero math spans for currency/escaped case `{case}`, got {spans:?}"
        );
    }

    // Mix of currency + real inline math on the same line:
    let mixed = r"Budget is $50 and $100, escaped \$25, while $x^2 + 1$ and $\alpha$ are math.";
    let spans = find_math_spans(mixed);
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0].content(mixed), "x^2 + 1");
    assert_eq!(spans[1].content(mixed), r"\alpha");

    let rendered = render_inline_math_unicode(mixed);
    assert_eq!(
        rendered,
        "Budget is $50 and $100, escaped $25, while x² + 1 and α are math."
    );
}

#[test]
fn math_in_blockquotes_drops_quote_markers_from_latex() {
    let cases = [
        // The reported theorem callout, and its CRLF form.
        (
            "> **Theorem.**\n> $$\n> a^2 + b^2 = c^2\n> $$",
            "> **Theorem.**\n> a² + b² = c²",
        ),
        (
            "> **Theorem.**\r\n> $$\r\n> a^2 + b^2 = c^2\r\n> $$\r\n",
            "> **Theorem.**\r\n> a² + b² = c²\r\n",
        ),
        ("> $$\n> x^2 + y^2\n> $$\n", "> x² + y²\n"),
        (
            "> \\[\n> x^2\n> \\]\n> Therefore done.",
            "> x²\n> Therefore done.",
        ),
        // Markers without a following space, nested quotes, and quotes indented in a list.
        (">$$\n>x^2\n>$$", ">x²"),
        ("> > $$\n> > x^2\n> > $$", "> > x²"),
        ("- item\n    > $$\n    > x^2\n    > $$", "- item\n    > x²"),
        // A list inside a quote.
        (
            "> - item\n>     $$\n>     x^2\n>     $$\n> - next",
            "> - item\n>     x²\n> - next",
        ),
        // Inline math that wraps onto the next quoted line.
        ("> so $x^2 +\n> y^2$ holds", "> so x² + y² holds"),
    ];
    for (input, expected) in cases {
        assert_eq!(render_inline_math_unicode(input), expected, "{input:?}");
    }
}

#[test]
fn math_in_blockquotes_keeps_greater_than_relations() {
    // Only the container's own marker is removed; a second `>` is part of the formula.
    let quoted = render_inline_math_unicode("> $$\n> a\n> > b\n> $$");
    assert_eq!(quoted, render_inline_math_unicode("> $$a > b$$"));
    assert_eq!(quoted.matches('>').count(), 2);

    // Outside a quote, a line that starts with `>` is an ordinary relation.
    assert_eq!(
        render_inline_math_unicode("where $$a\n> b$$"),
        render_inline_math_unicode("where $$a > b$$")
    );
}

#[test]
fn math_superscripts_subscripts_and_combined() {
    let ast = parse_latex(r"x_i^2 + y^2_i = r^{n+1}");
    assert_eq!(ast.render_unicode(), "xᵢ² + yᵢ² = rⁿ⁺¹");

    let combined = parse_latex(r"a_{k}^{2}");
    assert!(matches!(combined, MathNode::SubSuperscript { .. }));
    assert_eq!(combined.render_unicode(), "aₖ²");

    let flat_exp = parse_latex(r"e^{-x}");
    assert_eq!(flat_exp.render_unicode(), "e⁻ˣ");

    let nested_exp = parse_latex(r"e^{-x^2}");
    assert_eq!(nested_exp.render_unicode(), "e^(−x²)");
}

#[test]
fn math_fractions_and_nested_fractions() {
    let simple = parse_latex(r"\frac{a}{b}");
    assert!(matches!(simple, MathNode::Fraction { .. }));
    assert_eq!(simple.render_unicode(), "a/b");

    let compound = parse_latex(r"\frac{a + b}{c + d}");
    assert_eq!(compound.render_unicode(), "(a + b)/(c + d)");

    let nested = parse_latex(r"\frac{1}{1 + \frac{1}{x}}");
    assert_eq!(nested.render_unicode(), "1/(1 + 1/x)");
}

#[test]
fn math_roots_square_and_nth() {
    let sq = parse_latex(r"\sqrt{x}");
    assert!(matches!(sq, MathNode::Radical { index: None, .. }));
    assert_eq!(sq.render_unicode(), "√x");

    let compound = parse_latex(r"\sqrt{x^2 + 1}");
    assert_eq!(compound.render_unicode(), "√(x² + 1)");

    let cube = parse_latex(r"\sqrt[3]{27}");
    assert!(matches!(cube, MathNode::Radical { index: Some(_), .. }));
    assert_eq!(cube.render_unicode(), "³√27");

    let nth = parse_latex(r"\sqrt[n]{a + b}");
    assert_eq!(nth.render_unicode(), "ⁿ√(a + b)");
}

#[test]
fn math_greek_letters_lower_and_upper() {
    let lower = render_latex_unicode(
        r"\alpha \beta \gamma \delta \varepsilon \zeta \eta \theta \lambda \mu \pi \rho \sigma \tau \varphi \chi \psi \omega",
    );
    assert_eq!(lower, "αβγδεζηθλμπρστφχψω");

    let upper =
        render_latex_unicode(r"\Gamma \Delta \Theta \Lambda \Xi \Pi \Sigma \Phi \Psi \Omega");
    assert_eq!(upper, "ΓΔΘΛΞΠΣΦΨΩ");
}

#[test]
fn math_calculus_logic_set_operators() {
    let sum_rendered = render_latex_unicode(r"\sum_{i=1}^{n} i^2");
    assert_eq!(sum_rendered, "∑ᵢ₌₁ⁿ i²");

    let integral = render_latex_unicode(r"\int_0^\infty e^{-x}\,dx");
    assert!(integral.contains('∫'));
    assert!(integral.contains('₀'));
    assert!(integral.contains('∞'));

    let prod = render_latex_unicode(r"\prod_{k=1}^n k");
    assert!(prod.contains('∏'));

    let relations = render_latex_unicode(r"a \approx b \le c \ge d \ne e \rightarrow f");
    assert_eq!(relations, "a ≈ b ≤ c ≥ d ≠ e → f");

    let logic_sets = render_latex_unicode(r"\forall x \in \mathbb{R}, \exists y \notin \emptyset");
    assert!(logic_sets.contains('∀'));
    assert!(logic_sets.contains('∈'));
    assert!(logic_sets.contains('ℝ'));
    assert!(logic_sets.contains('∃'));
    assert!(logic_sets.contains('∉'));
    assert!(logic_sets.contains('∅'));

    let vector_calc =
        render_latex_unicode(r"\nabla \cdot \vec{E} = \frac{\partial \rho}{\partial t}");
    assert!(vector_calc.contains('∇'));
    assert!(vector_calc.contains('·'));
    assert!(vector_calc.contains('∂'));
}

#[test]
fn math_matrices_and_environments() {
    let pmat = parse_latex(r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}");
    assert!(matches!(
        pmat,
        MathNode::Matrix {
            style: MatrixStyle::Paren,
            ref rows
        } if rows.len() == 2 && rows[0].len() == 2 && rows[1].len() == 2
    ));
    assert_eq!(pmat.render_unicode(), "(1, 2; 3, 4)");

    let bmat = parse_latex(r"\begin{bmatrix} a & b \\ c & d \end{bmatrix}");
    assert_eq!(bmat.render_unicode(), "[a, b; c, d]");

    let det = parse_latex(r"\begin{vmatrix} x & 0 \\ 0 & y \end{vmatrix}");
    assert_eq!(det.render_unicode(), "|x, 0; 0, y|");

    let cases = parse_latex(r"\begin{cases} x & x \ge 0 \\ -x & x < 0 \end{cases}");
    assert!(matches!(
        cases,
        MathNode::Matrix {
            style: MatrixStyle::Cases,
            ..
        }
    ));
    let rendered_cases = cases.render_unicode();
    assert!(rendered_cases.contains('≥'));
    assert!(rendered_cases.contains('{'));
}

#[test]
fn math_delimiters_accents_and_text() {
    let expr = parse_latex(r"P(\text{win}) = \left( \frac{\hat{x} + \bar{y}}{2} \right)");
    let rendered = expr.render_unicode();
    assert!(rendered.contains("P(win) = "));
    assert!(rendered.contains("x\u{0302}"));
    assert!(rendered.contains("y\u{0304}"));

    let unknown = parse_latex(r"\customcmd + x");
    assert!(unknown.render_unicode().contains(r"\customcmd"));
}

#[test]
fn math_common_commands_render_without_raw_latex() {
    let cases = [
        // Relations, arrows, and delimiters
        (r"P(A \mid B)", "P(A ∣ B)"),
        (r"\{x \mid x > 0\}", "{x ∣ x > 0}"),
        (r"\lvert x \rvert", "|x|"),
        (r"\lVert x \rVert", "‖x‖"),
        (r"\left\lvert x \right\rvert", "|x|"),
        (r"f \colon A \to B", "f: A → B"),
        (r"A^\dagger", "A^†"),
        (r"a \dagger b", "a † b"),
        (r"a \triangleq b", "a ≜ b"),
        (r"a \coloneqq -b", "a ≔ −b"),
        (r"a \nleq b", "a ≰ b"),
        (r"a \lneq b", "a ⪇ b"),
        (r"a \lesssim b", "a ≲ b"),
        (r"a \succ b", "a ≻ b"),
        (r"a \prec b", "a ≺ b"),
        (r"A \hookrightarrow B", "A ↪ B"),
        (r"A \rightleftharpoons B", "A ⇌ B"),
        (r"\square", "□"),
        (r"\checkmark", "✓"),
        (r"a \diamond b", "a ⋄ b"),
        (r"\bigoplus_{i} V_i", "⨁ᵢ Vᵢ"),
        (r"G \backslash H", "G ∖ H"),
        // Boxes
        (r"\boxed{42}", "42"),
        (
            r"\text{Final answer: } \boxed{x = 3}",
            "Final answer: x = 3",
        ),
        (r"x = \boxed{7}", "x = 7"),
        // Labels above and below
        (r"a \overset{def}{=} b", "a =ᵈᵉᶠ b"),
        (r"a \stackrel{?}{=} -b", "a =^? −b"),
        (r"\underset{x}{\min} f", "minₓ f"),
        (r"\underbrace{x+y}_{n}", "(x + y)ₙ"),
        (r"\overbrace{x+y}^{n} + z", "(x + y)ⁿ + z"),
        (r"A \xrightarrow{f} B", "A →ᶠ B"),
        (r"A \xrightarrow[g]{f} B", "A →_gᶠ B"),
        // Pass-through commands
        (r"\cancel{x} + y", "x + y"),
        (r"\color{red}{x}", "x"),
        (r"\color{red} x + y", "x + y"),
        (r"\textcolor[rgb]{1,0,0}{x} + y", "x + y"),
        // Negation
        (r"x \not\in A", "x ∉ A"),
        (r"x \not= y", "x ≠ y"),
        (r"x \not{\subset} A", "x ⊄ A"),
        (r"x \not\ll y", "x ≪\u{338} y"),
        (r"X \not\!\perp\!\!\!\perp Y", "X⊥\u{338}⊥Y"),
        (r"X_n \not\xrightarrow{p} X", "Xₙ ↛ᵖ X"),
        (r"a \not\overset{d}{=} b", "a ≠ᵈ b"),
        (r"a \not\stackrel{?}{=} b", "a ≠^? b"),
        (r"a \not\mathcal{R} b", "aR\u{338}b"),
        (r"a \not{\;=\;} b", "a ≠ b"),
        (r"a \not\text{ in } b", "a i\u{338}n b"),
        (r"a \cancel{=} b", "a ≠ b"),
        (r"a \cancel{\;=\;} b", "a ≠ b"),
        (r"X \cancel{\perp} Y", "X⊥\u{338}Y"),
        (r"X \cancel{\perp\!\!\!\perp} Y", "X⊥\u{338}⊥Y"),
        (r"a \cancel{\parallel} b", "a ∦ b"),
        (r"\cancel{\sin x} + y", "sin x + y"),
        (r"\cancel{2} + y", "2 + y"),
        // Punctuation and signs next to a box
        (r"\boxed{42}.", "42."),
        (r"\boxed{50}\%", "50%"),
        (r"x = -\boxed{3}", "x = −3"),
        (r"a - \boxed{3}", "a − 3"),
        (r"\boxed{x} = ?", "x = ?"),
        // Numbering
        (r"E = m \tag{1}", "E = m (1)"),
        (r"E = m \tag{Eq. A-1}", "E = m (Eq. A-1)"),
        (r"E = m \tag*{A 1}", "E = m A 1"),
        (r"E = m \tag{$\ast$}", "E = m (∗)"),
        (r"\label{eq:1} E = m", "E = m"),
        // Without the closing brace, nothing may disappear.
        (r"\color{red x + y", "redx + y"),
        (r"\textcolor{red x + y", "redx + y"),
        (r"a = \label{eq b + c", "a = eqb + c"),
    ];
    for (latex, expected) in cases {
        let rendered = render_latex_unicode(latex);
        assert_eq!(rendered, expected, "source: {latex}");
        assert!(!rendered.contains('\\'), "source: {latex}");
    }

    // These keep their structure so the display card can draw a frame or stacked labels.
    assert!(matches!(parse_latex(r"\boxed{42}"), MathNode::Boxed(_)));
    for latex in [
        r"\overset{def}{=}",
        r"\xrightarrow{f}",
        r"\underbrace{x}_{n}",
    ] {
        assert!(
            matches!(parse_latex(latex), MathNode::Stacked { .. }),
            "source: {latex}"
        );
    }
}

#[test]
fn math_negation_stays_visible_where_no_symbol_can_be_struck() {
    for (latex, expected) in [
        (r"a \not\preccurlyeq b", r"a \not \preccurlyeq b"),
        (r"a \not\frac{b}{c}", r"a \not b/c"),
        (r"a \not\left(b\right)", r"a \not (b)"),
        (r"a \not{} = b", r"a \not = b"),
        (r"a \not", r"a \not"),
    ] {
        assert_eq!(render_latex_unicode(latex), expected, "source: {latex}");
    }
}

#[test]
fn math_bars_do_not_split_table_cells() {
    use markdown::mdast::Node;

    let table = "| $\\lvert a \\rvert$ | name |\n| --- | --- |\n| $\\lvert x \\rvert$ | abs |\n";
    let rendered = render_inline_math_unicode(table);
    let cells: Vec<String> = markdown_nodes(&rendered)
        .iter()
        .filter(|node| matches!(node, Node::TableCell(_)))
        .map(ToString::to_string)
        .collect();
    assert_eq!(cells, ["|a|", "name", "|x|", "abs"], "{rendered}");
}

#[test]
fn math_unknown_commands_keep_surrounding_spaces() {
    for (latex, expected) in [
        (r"a \customcmd b", r"a \customcmd b"),
        (r"a \customcmd_1 b", r"a \customcmd₁ b"),
        (r"a \foo \bar b", "a \\foo b\u{304}"),
        (r"(\customcmd)", r"(\customcmd)"),
        (r"\customcmd.", r"\customcmd."),
        (r"-\customcmd", r"−\customcmd"),
        (r"\customcmd(x)", r"\customcmd(x)"),
        (r"\text{if } \customcmd", r"if \customcmd"),
    ] {
        assert_eq!(render_latex_unicode(latex), expected, "source: {latex}");
    }
}

#[test]
fn math_malformed_and_unclosed_inputs_never_panic() {
    let malformed = [
        "",
        "   ",
        "{",
        "{{{",
        "}}}",
        "^",
        "_",
        "x^",
        "x_",
        "x^2^3_4_5",
        r"\frac",
        r"\frac{a}",
        r"\frac{a}{",
        r"\sqrt",
        r"\sqrt[3",
        r"\sqrt[3]{x",
        r"\left( x + 1",
        r"\right)",
        r"\begin{pmatrix} 1 & 2 \\ 3",
        r"\begin{pmatrix} 1 \end{bmatrix}",
        r"\end{pmatrix}",
        r"\",
        r"\\\",
        r"\text{unclosed text",
        r"\boxed",
        r"\boxed{",
        r"\overset{a}",
        r"\underbrace",
        r"\underbrace{x}_",
        r"\xrightarrow[a",
        r"\not",
        r"\not}",
        r"\color",
        r"{\color}",
        r"\color[",
        r"\textcolor{red}",
        r"\label",
        r"\label{eq",
        r"\tag",
        r"\tag*",
        r"\tag{1",
        r"\tag{\tag{\tag{",
    ];

    for input in malformed {
        let detailed = parse_latex_detailed(input);
        let _ = detailed.ast.render_unicode();
        let _ = detailed.ast.node_count();
    }
}

#[test]
fn math_deep_nesting_and_large_input_dos_guards() {
    // Deep brace nesting beyond MAX_MATH_DEPTH
    let depth = MAX_MATH_DEPTH + 100;
    let deep_braces = format!("{}{}{}", "{".repeat(depth), "x", "}".repeat(depth));
    let res = parse_latex_detailed(&deep_braces);
    assert!(res.truncated);
    assert!(!res.warnings.is_empty());

    // Deep nested fractions
    let deep_frac = format!("{}{}{}", r"\frac{1}{".repeat(depth), "x", "}".repeat(depth));
    let res_frac = parse_latex_detailed(&deep_frac);
    assert!(res_frac.truncated);

    // Commands that nest through unbraced arguments
    for command in [r"\hat", r"\not", r"\boxed", r"\cancel", r"\underbrace"] {
        let unbraced = parse_latex_detailed(&command.repeat(MAX_MATH_TOKENS));
        assert!(unbraced.truncated, "command: {command}");
        let _ = unbraced.ast.render_unicode();
    }

    // Oversized matrix exceeding MAX_MATRIX_CELLS
    let cells = vec!["1"; MAX_MATRIX_CELLS + 50].join(" & ");
    let huge_mat = format!(r"\begin{{pmatrix}} {cells} \end{{pmatrix}}");
    let res_mat = parse_latex_detailed(&huge_mat);
    assert!(res_mat.truncated);

    // Oversized raw input exceeding MAX_MATH_INPUT_BYTES
    let huge_input = "x + ".repeat((MAX_MATH_INPUT_BYTES / 4) + 100);
    let res_huge = parse_latex_detailed(&huge_input);
    assert!(res_huge.truncated);
}

#[test]
fn math_unicode_and_cjk_labels() {
    let cjk = r"公式: $\text{速度} = \frac{\text{距離}}{\text{時間}}$ です。";
    let segments = split_inline_math(cjk);
    assert_eq!(segments.len(), 3);
    let rendered = render_inline_math_unicode(cjk);
    assert_eq!(rendered, "公式: 速度 = 距離/時間 です。");
}

#[test]
fn math_serde_roundtrip() {
    let ast = parse_latex(r"\sum_{i=1}^n \frac{\alpha_i}{\sqrt{x_i^2 + 1}}");
    let json = serde_json::to_string(&ast).expect("serialize MathNode");
    let roundtrip: MathNode = serde_json::from_str(&json).expect("deserialize MathNode");
    assert_eq!(ast, roundtrip);

    let segments = split_inline_math(r"Value $x^2$ and $$y_i$$");
    let seg_json = serde_json::to_string(&segments).expect("serialize MathSegment");
    let seg_roundtrip: Vec<MathSegment> =
        serde_json::from_str(&seg_json).expect("deserialize MathSegment");
    assert_eq!(segments, seg_roundtrip);

    let rich = split_rich_blocks("# Title\n\n$$x^2$$\n\n```mermaid\nflowchart TD\nA-->B\n```\n");
    let rich_json = serde_json::to_string(&rich).expect("serialize RichBlock");
    let rich_roundtrip: Vec<RichBlock> =
        serde_json::from_str(&rich_json).expect("deserialize RichBlock");
    assert_eq!(rich, rich_roundtrip);
}

#[test]
fn math_fuzz_property_never_panics() {
    let mut rng = SplitMix64::new(0x5EED_CAFE_1234_5678);
    let fragments = [
        "$",
        "$$",
        r"\$",
        r"\[",
        r"\]",
        r"\(",
        r"\)",
        "~~~",
        "{",
        "}",
        "[",
        "]",
        "^",
        "_",
        "&",
        r"\\",
        r"\frac",
        r"\sqrt",
        r"\alpha",
        r"\sum",
        r"\begin{pmatrix}",
        r"\end{pmatrix}",
        r"\left(",
        r"\right)",
        r"\text{日本語}",
        r"\boxed",
        r"\underbrace",
        r"\not",
        r"\tag{",
        r"\color{red}",
        r"\customcmd",
        "`$x$`",
        "$50",
        "$100",
        " ",
        "\n",
        "\n\n",
        "x",
        "42",
        "+",
        "-",
        "🚀",
    ];

    for _ in 0..250 {
        let len = (rng.next_u64() % 32) + 1;
        let mut s = String::new();
        for _ in 0..len {
            s.push_str(rng.choose(&fragments));
        }
        let spans = find_math_spans(&s);
        for span in &spans {
            assert!(span.start <= span.content_start);
            assert!(span.content_start <= span.content_end);
            assert!(span.content_end <= span.end);
            assert!(span.end <= s.len());
            assert!(s.is_char_boundary(span.start));
            assert!(s.is_char_boundary(span.end));
        }
        let _ = split_inline_math(&s);
        let detailed = parse_latex_detailed(&s);
        let _ = detailed.ast.render_unicode();
    }
}

/// Parses rendered prose with the constructs that gpui-kit's `TextView` enables and returns
/// every node in document order.
fn markdown_nodes(rendered: &str) -> Vec<markdown::mdast::Node> {
    fn collect(node: &markdown::mdast::Node, out: &mut Vec<markdown::mdast::Node>) {
        out.push(node.clone());
        for child in node.children().into_iter().flatten() {
            collect(child, out);
        }
    }
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_text = true;
    options.constructs.math_flow = true;
    let root = markdown::to_mdast(rendered, &options).expect("Markdown without MDX always parses");
    let mut nodes = Vec::new();
    collect(&root, &mut nodes);
    nodes
}

/// Asserts that `source` displays as one paragraph of plain text equal to `expected`.
#[track_caller]
fn assert_displays_as_plain_text(source: &str, expected: &str) {
    use markdown::mdast::Node;

    let rendered = render_inline_math_unicode(source);
    let mut shown = String::new();
    for node in markdown_nodes(&rendered) {
        match node {
            Node::Root(_) | Node::Paragraph(_) => {}
            Node::Text(text) => shown.push_str(&text.value),
            other => panic!("`{source}` rendered as `{rendered}`, which contains {other:?}"),
        }
    }
    assert_eq!(shown, expected, "source `{source}`, rendered `{rendered}`");
}

#[test]
fn math_paren_delimiters_render_like_inline_dollars() {
    assert_eq!(render_inline_math_unicode(r"\(x^2\)"), "x²");
    for content in [
        "x",
        "ABC",
        "x^2 + y^2",
        r"\pi r^2",
        r" \alpha ",
        "a < b",
        "speed = distance / time",
    ] {
        let paren = format!(r"The value \({content}\) here");
        let spans = find_math_spans(&paren);
        assert_eq!(spans.len(), 1, "{paren}");
        assert!(!spans[0].display);
        assert_eq!(spans[0].content(&paren), content);
        assert_eq!(
            render_inline_math_unicode(&paren),
            render_inline_math_unicode(&format!("The value ${}$ here", content.trim())),
        );
    }

    for literal in [
        r"Escaped backslash \\(x^2\\) stays",
        r"Code `\(x^2\)` stays",
        r"Unclosed \(x^2 stays",
        "Paragraph \\(x\n\ny\\) break",
        r"Empty \(\) stays",
        r"Prose \(see the docs\) stays",
    ] {
        assert_eq!(render_inline_math_unicode(literal), literal);
    }
}

#[test]
fn math_escaped_parens_after_names_and_in_addresses_are_not_math() {
    for literal in [
        r"[CreateFile](https://msdn.microsoft.com/en-us/library/windows/desktop/aa363858\(v=vs.85\).aspx)",
        r"[Template](https://en.wikipedia.org/wiki/Template_\(C%2B%2B\))",
        r"call f\(x\) and g\(a, b\)",
        // The address is skipped even if its content has LaTeX syntax or follows a separator.
        r"[a](https://example.com/-\(x_1\)) and ![b](../img/\(2\).png 'title')",
        r"[a](<my docs/\(x^2\).md>)",
        r"[a](x_(b)/\(c\))",
        r"See https://example.com/-\(x^2\) and <https://example.com/\[a_1\]>",
        "[a]: https://example.com/-\\(v=1\\)",
        r"**f**\(x\), `g`\(x\), h_\(x\), v\[0\]\(x\), f\(x\)\(y\)",
    ] {
        assert_eq!(find_math_spans(literal), Vec::new(), "{literal}");
        assert_eq!(render_inline_math_unicode(literal), literal);
    }

    for (source, expected) in [
        (r"where\(x^2\) is", "wherex² is"),
        (r"\(x\)\(y\)", "xy"),
        (r"a [link](/a\(b\)) and \(y\)", r"a [link](/a\(b\)) and y"),
        (r"[\(x\)](/a\(b\))", r"[x](/a\(b\))"),
        // Not a link: an address has no spaces.
        (r"[0, 1](\( x + y \))", "[0, 1](x + y)"),
        (r"https://example.com \(x\)", "https://example.com x"),
    ] {
        assert_eq!(render_inline_math_unicode(source), expected, "{source}");
    }
}

#[test]
fn math_in_html_blocks_uses_html_escapes() {
    for (source, expected) in [
        (
            r#"<p align="center">$|x| \le 1$</p>"#,
            r#"<p align="center">|x| ≤ 1</p>"#,
        ),
        (
            r"<DIV>costs \$5, $a < b$</DIV>",
            "<DIV>costs $5, a &lt; b</DIV>",
        ),
        // An inline tag begins a paragraph, whose Markdown is parsed.
        (r"<b>x</b> $|x|$", r"<b>x</b> \|x\|"),
    ] {
        assert_eq!(render_inline_math_unicode(source), expected, "{source}");
    }
}

#[test]
fn math_escaped_brackets_in_prose_are_not_display_math() {
    for literal in [
        r"See \[1\]",
        r"See \[1\] and \[2\] for details.",
        r"\[1\] Smith, J. (2020)",
        r"array\[i\] = 0",
        r"Press \[Enter\] to continue",
        r"Footnote \[^1\] label",
        r"Set \[user_name\] or \[key=value\]",
        r"- \[ \] open task",
        r"- \[x\]",
        r"Link \[https://example.com/a_b?c=d\]",
    ] {
        assert_eq!(find_math_spans(literal), Vec::new(), "{literal}");
        assert_eq!(render_inline_math_unicode(literal), literal);
    }

    // Math inside escaped brackets is still found on its own.
    assert_eq!(
        render_inline_math_unicode(r"\[see $x^2$ and \(y^2\)\]"),
        r"\[see x² and y²\]"
    );

    for math in [
        r"so \[E = mc^2\] holds",
        r"so \[\frac{1}{2}\] holds",
        r"so \[a = b\] holds",
        r"so \[x_i\] holds",
        "1. \\[\n   a + b\n   \\]",
        "- item:\n     \\[\n     a + b\n     \\]\n  end",
        r"> \[n + 1\]",
        r"> > \[n + 1\]",
    ] {
        let spans = find_math_spans(math);
        assert_eq!(spans.len(), 1, "{math}");
        assert!(spans[0].display);
    }
}

#[test]
fn math_scan_of_unmatched_delimiters_is_linear() {
    for unit in [
        r"\[a ",
        r"\(a ",
        r"\[a \(b ",
        "$$a ` ",
        "$a ` ",
        "~",
        "](",
        "](<",
        "://",
    ] {
        let scan = |bytes: usize| {
            // The first letter keeps a run of `~` from opening a code fence.
            let input = format!("x{}", unit.repeat(bytes / unit.len()));
            (0..5)
                .map(|_| {
                    let start = std::time::Instant::now();
                    std::hint::black_box(find_math_spans(&input));
                    start.elapsed()
                })
                .min()
                .expect("five samples")
        };
        // Sixteen times the input takes about 16x as long when linear and 256x when quadratic.
        // The ratio holds in debug builds and on slow machines, unlike an absolute limit.
        // A busy machine can still slow the long runs down more than the short ones, so a failed
        // comparison is repeated. Quadratic code fails each time.
        let is_linear = || scan(160_000) < scan(10_000) * 80;
        assert!(
            (0..4).any(|_| is_linear()),
            "`{unit}`: 160 KB took over 80 times as long as 10 KB"
        );
    }
}

#[test]
fn math_output_is_not_reinterpreted_as_markdown() {
    for (source, expected) in [
        (
            "The convolution $f * g$ and $g * h$ commute.",
            "The convolution f*g and g*h commute.",
        ),
        ("Let $x_1 * y_1 * z$", "Let x₁*y₁*z"),
        ("$p^*$, $q^*$ are optima", "p^*, q^* are optima"),
        ("$[0,1]$(see docs)", "[0, 1](see docs)"),
        ("[a]$(b)$", "[a](b)"),
        (r"$\text{# x}$ leads", "# x leads"),
        // Prices around escaped math must not pair up into a dollar span that shows `\*`.
        (
            r"Costs $5 or \$6 for $f*g$, else $10.",
            "Costs $5 or $6 for f*g, else $10.",
        ),
    ] {
        assert_displays_as_plain_text(source, expected);
    }
}

#[test]
fn math_rendering_leaves_code_unchanged() {
    let rendered = render_inline_math_unicode(r"Use `echo \$HOME` and $a^2$, \$5");
    assert_eq!(rendered, r"Use `echo \$HOME` and a², $5");
    assert!(markdown_nodes(&rendered).iter().any(
        |node| matches!(node, markdown::mdast::Node::InlineCode(code) if code.value == r"echo \$HOME")
    ));

    for literal in [
        r"Code `\[x^2\]` and ``\(x^2\)`` and `$x$`",
        r"Pay $5, then run `a$` or \[x^2 `\]`",
        "- item\n  ~~~sh\n  echo $x$ \\(x^2\\)\n  ~~~",
        "- item\n    ```sh\n    echo $x$ still streaming",
    ] {
        assert_eq!(render_inline_math_unicode(literal), literal);
    }
}
