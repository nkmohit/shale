use shale_core::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, MAX_MATH_DEPTH, MAX_MATH_INPUT_BYTES,
    MAX_MATRIX_CELLS, MAX_MERMAID_EDGES, MAX_MERMAID_INPUT_BYTES, MAX_MERMAID_NESTING,
    MAX_MERMAID_NODES, MarkdownBlockKind, MathNode, MathSegment, MatrixStyle, MermaidError,
    NodeShape, RichBlock, find_math_spans, parse_and_layout_mermaid, parse_latex,
    parse_latex_detailed, render_inline_math_unicode, render_latex_unicode, split_frozen_and_tail,
    split_inline_math, split_markdown_blocks, split_rich_blocks, split_rich_frozen_and_tail,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn choose<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        let idx = (self.next_u64() as usize) % slice.len();
        &slice[idx]
    }
}

fn assert_graph_invariants(g: &LayoutGraph) {
    assert!(g.width.is_finite() && g.width > 0.0);
    assert!(g.height.is_finite() && g.height > 0.0);
    assert!(g.nodes.len() <= MAX_MERMAID_NODES);
    assert!(g.edges.len() <= MAX_MERMAID_EDGES);

    for node in &g.nodes {
        assert!(!node.id.is_empty());
        assert!(node.x.is_finite() && node.x >= 0.0);
        assert!(node.y.is_finite() && node.y >= 0.0);
        assert!(node.w.is_finite() && node.w > 0.0);
        assert!(node.h.is_finite() && node.h > 0.0);
        assert!(node.x + node.w <= g.width + 0.01);
        assert!(node.y + node.h <= g.height + 0.01);
    }

    for edge in &g.edges {
        assert!(edge.points.len() >= 2);
        for pt in &edge.points {
            assert!(pt.x.is_finite() && pt.x >= 0.0 && pt.x <= g.width + 0.01);
            assert!(pt.y.is_finite() && pt.y >= 0.0 && pt.y <= g.height + 0.01);
        }
    }
}

fn assert_nodes_non_overlapping(g: &LayoutGraph) {
    for i in 0..g.nodes.len() {
        for j in (i + 1)..g.nodes.len() {
            let a = &g.nodes[i];
            let b = &g.nodes[j];
            let sep_x = a.x + a.w <= b.x + 0.01 || b.x + b.w <= a.x + 0.01;
            let sep_y = a.y + a.h <= b.y + 0.01 || b.y + b.h <= a.y + 0.01;
            assert!(
                sep_x || sep_y,
                "nodes `{}` ({:?}) and `{}` ({:?}) overlap",
                a.id,
                (a.x, a.y, a.w, a.h),
                b.id,
                (b.x, b.y, b.w, b.h)
            );
        }
    }
}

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

// ===========================================================================
// Mermaid Diagram Tests (15..=26)
// ===========================================================================

#[test]
fn mermaid_flowchart_td_and_shapes() {
    let src = r#"
flowchart TD
    A[Start Process] --> B{Valid Input?}
    B -->|Yes| C([Run Worker])
    B -- No --> D((Error))
    C -.-> E[(SQLite DB)]
    C ==> F[[Subroutine]]
    E --> G{{Finish}}
"#;

    let graph = parse_and_layout_mermaid(src).expect("parse flowchart TD");
    assert_eq!(graph.kind, DiagramKind::Flowchart);
    assert_eq!(graph.direction, FlowDirection::TopDown);
    assert_eq!(graph.nodes.len(), 7);
    assert_eq!(graph.edges.len(), 6);
    assert!(!graph.truncated);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);

    let shape_of = |id: &str| graph.nodes.iter().find(|n| n.id == id).map(|n| n.shape);
    assert_eq!(shape_of("A"), Some(NodeShape::Rectangle));
    assert_eq!(shape_of("B"), Some(NodeShape::Diamond));
    assert_eq!(shape_of("C"), Some(NodeShape::Stadium));
    assert_eq!(shape_of("D"), Some(NodeShape::Circle));
    assert_eq!(shape_of("E"), Some(NodeShape::Cylinder));
    assert_eq!(shape_of("F"), Some(NodeShape::Subroutine));
    assert_eq!(shape_of("G"), Some(NodeShape::Hexagon));

    // Top-down layering: A above B, B above C and D, E above G.
    let y_of = |id: &str| {
        graph
            .nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| n.y)
            .unwrap()
    };
    assert!(y_of("A") < y_of("B"));
    assert!(y_of("B") < y_of("C"));
    assert!(y_of("B") < y_of("D"));
    assert!(y_of("E") < y_of("G"));

    // Verify edge labels and styles.
    let yes_edge = graph
        .edges
        .iter()
        .find(|e| e.from == "B" && e.to == "C")
        .unwrap();
    assert_eq!(yes_edge.label.as_deref(), Some("Yes"));
    assert_eq!(yes_edge.style, EdgeStyle::Solid);

    let no_edge = graph
        .edges
        .iter()
        .find(|e| e.from == "B" && e.to == "D")
        .unwrap();
    assert_eq!(no_edge.label.as_deref(), Some("No"));

    let dashed_edge = graph
        .edges
        .iter()
        .find(|e| e.from == "C" && e.to == "E")
        .unwrap();
    assert_eq!(dashed_edge.style, EdgeStyle::Dashed);

    let thick_edge = graph
        .edges
        .iter()
        .find(|e| e.from == "C" && e.to == "F")
        .unwrap();
    assert_eq!(thick_edge.style, EdgeStyle::Thick);
}

#[test]
fn mermaid_flowchart_all_directions_lr_bt_rl() {
    let lr = parse_and_layout_mermaid("graph LR\n  A --> B --> C").expect("LR");
    assert_eq!(lr.direction, FlowDirection::LeftRight);
    assert_graph_invariants(&lr);
    assert_nodes_non_overlapping(&lr);
    assert!(lr.nodes[0].x < lr.nodes[1].x && lr.nodes[1].x < lr.nodes[2].x);

    let bt = parse_and_layout_mermaid("flowchart BT\n  A --> B --> C").expect("BT");
    assert_eq!(bt.direction, FlowDirection::BottomTop);
    assert_graph_invariants(&bt);
    assert_nodes_non_overlapping(&bt);
    assert!(bt.nodes[0].y > bt.nodes[1].y && bt.nodes[1].y > bt.nodes[2].y);

    let rl = parse_and_layout_mermaid("flowchart RL\n  A --> B --> C").expect("RL");
    assert_eq!(rl.direction, FlowDirection::RightLeft);
    assert_graph_invariants(&rl);
    assert_nodes_non_overlapping(&rl);
    assert!(rl.nodes[0].x > rl.nodes[1].x && rl.nodes[1].x > rl.nodes[2].x);
}

#[test]
fn mermaid_flowchart_chained_edges_fanout_and_subgraphs() {
    let src = r#"
%% Architecture overview
flowchart LR
    subgraph Frontend
        UI[GPUI Canvas]
        Cmd[Command Palette]
    end
    UI & Cmd --> Core[shale-core]; Core --> Store[shale-store]
    classDef primary fill:#222
    class Core primary
"#;

    let graph = parse_and_layout_mermaid(src).expect("parse subgraph + fanout");
    assert_eq!(graph.nodes.len(), 4);
    assert_eq!(graph.edges.len(), 3);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);
}

#[test]
fn mermaid_flowchart_cyclic_and_self_loop_graphs() {
    let src = r#"
flowchart TD
    A[Idle] --> B[Fetch]
    B --> C[Parse]
    C --> A
    B --> B
    C --> D[Done]
    D --> B
"#;

    let graph = parse_and_layout_mermaid(src).expect("layout cyclic graph");
    assert_eq!(graph.nodes.len(), 4);
    assert_eq!(graph.edges.len(), 6);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);

    // Self-loop edge B -> B must have a 4-point loop.
    let self_loop = graph
        .edges
        .iter()
        .find(|e| e.from == "B" && e.to == "B")
        .unwrap();
    assert_eq!(self_loop.points.len(), 4);
}

#[test]
fn mermaid_sequence_diagram_participants_and_messages() {
    let src = r#"
sequenceDiagram
    actor U as User
    participant UI as GPUI Client
    participant API as LLM Provider
    U->>+UI: Send prompt
    UI->>+API: POST /v1/messages
    loop Token Stream
        API-->>UI: SSE delta
        UI->>UI: Layout tail block
    end
    API-->>-UI: [DONE]
    UI-->>-U: Render complete
"#;

    let graph = parse_and_layout_mermaid(src).expect("parse sequenceDiagram");
    assert_eq!(graph.kind, DiagramKind::Sequence);
    assert_eq!(graph.nodes.len(), 3);
    assert_eq!(graph.edges.len(), 6);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);

    assert_eq!(graph.nodes[0].label, "User");
    assert_eq!(graph.nodes[1].label, "GPUI Client");
    assert_eq!(graph.nodes[2].label, "LLM Provider");
    assert!(
        graph
            .nodes
            .iter()
            .all(|n| n.shape == NodeShape::Participant)
    );

    // Participants arranged horizontally left-to-right at uniform y.
    assert!(graph.nodes[0].x < graph.nodes[1].x);
    assert!(graph.nodes[1].x < graph.nodes[2].x);
    assert!((graph.nodes[0].y - graph.nodes[1].y).abs() < 0.01);

    // Messages advance strictly downward in y.
    for pair in graph.edges.windows(2) {
        assert!(pair[0].points[0].y < pair[1].points[0].y);
    }
    assert_eq!(graph.edges[0].label.as_deref(), Some("Send prompt"));
    assert_eq!(graph.edges[2].style, EdgeStyle::Return);
}

#[test]
fn mermaid_state_diagram_v2_transitions_and_composite() {
    let src = r#"
stateDiagram-v2
    direction LR
    [*] --> Idle
    state "Active Session" as Active {
        Idle --> Streaming : submit
        Streaming --> Idle : cancel
    }
    Streaming --> Completed : finish
    Completed --> [*]
"#;

    let graph = parse_and_layout_mermaid(src).expect("parse stateDiagram-v2");
    assert_eq!(graph.kind, DiagramKind::State);
    assert_eq!(graph.direction, FlowDirection::LeftRight);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);

    assert!(graph.nodes.iter().any(|n| n.shape == NodeShape::StateStart));
    assert!(graph.nodes.iter().any(|n| n.shape == NodeShape::StateEnd));
    assert!(
        graph.edges.iter().any(|e| e.from == "Idle"
            && e.to == "Streaming"
            && e.label.as_deref() == Some("submit"))
    );
}

#[test]
fn mermaid_unicode_and_cjk_labels_sizing() {
    let src = r#"
flowchart TD
    A[ASCII] --> B[日本語の長いラベルテキスト]
    B --> C["🚀 デプロイ完了<br/>v1.0"]
"#;

    let graph = parse_and_layout_mermaid(src).expect("parse CJK flowchart");
    assert_eq!(graph.nodes.len(), 3);
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);

    let ascii_node = graph.nodes.iter().find(|n| n.id == "A").unwrap();
    let cjk_node = graph.nodes.iter().find(|n| n.id == "B").unwrap();
    let multiline_node = graph.nodes.iter().find(|n| n.id == "C").unwrap();
    assert!(cjk_node.w > ascii_node.w);
    assert!(multiline_node.h > ascii_node.h);
    assert!(multiline_node.label.contains('\n'));
}

#[test]
fn mermaid_determinism_identical_across_runs() {
    let src = r#"
flowchart TD
    N1 --> N2
    N1 --> N3
    N2 --> N4
    N3 --> N4
    N4 --> N2
    N3 --> N5
    N5 --> N1
"#;
    let first = parse_and_layout_mermaid(src).expect("first layout");
    for _ in 0..10 {
        let again = parse_and_layout_mermaid(src).expect("repeat layout");
        assert_eq!(first, again);
    }
}

#[test]
fn mermaid_bounded_caps_nodes_edges_nesting_and_size() {
    // 1. Oversized input bytes rejected immediately
    let huge = format!(
        "flowchart TD\n{}",
        "A --> B\n".repeat((MAX_MERMAID_INPUT_BYTES / 8) + 10)
    );
    assert!(matches!(
        parse_and_layout_mermaid(&huge),
        Err(MermaidError::InputTooLarge { .. })
    ));

    // 2. Excess nodes capped at MAX_MERMAID_NODES
    let mut many_nodes = String::from("flowchart TD\n");
    for i in 0..(MAX_MERMAID_NODES + 40) {
        many_nodes.push_str(&format!("N{i} --> N{}\n", i + 1));
    }
    let g_nodes = parse_and_layout_mermaid(&many_nodes).expect("bounded nodes");
    assert_eq!(g_nodes.nodes.len(), MAX_MERMAID_NODES);
    assert!(g_nodes.truncated);
    assert_graph_invariants(&g_nodes);

    // 3. Excess edges capped at MAX_MERMAID_EDGES
    let mut many_edges = String::from("flowchart TD\n");
    for i in 0..(MAX_MERMAID_EDGES + 60) {
        let u = i % 30;
        let v = (i * 7 + 3) % 30;
        many_edges.push_str(&format!("N{u} --> N{v}\n"));
    }
    let g_edges = parse_and_layout_mermaid(&many_edges).expect("bounded edges");
    assert_eq!(g_edges.edges.len(), MAX_MERMAID_EDGES);
    assert!(g_edges.truncated);
    assert_graph_invariants(&g_edges);

    // 4. Deep subgraph nesting guarded by MAX_MERMAID_NESTING
    let mut deep_sub = String::from("flowchart TD\nRoot --> Leaf\n");
    for i in 0..(MAX_MERMAID_NESTING + 20) {
        deep_sub.push_str(&format!("subgraph S{i}\n"));
    }
    deep_sub.push_str("Inner1 --> Inner2\n");
    for _ in 0..(MAX_MERMAID_NESTING + 20) {
        deep_sub.push_str("end\n");
    }
    let g_deep = parse_and_layout_mermaid(&deep_sub).expect("bounded nesting");
    assert!(g_deep.truncated);
    assert_graph_invariants(&g_deep);
}

#[test]
fn mermaid_malformed_and_empty_inputs_never_panic() {
    assert_eq!(parse_and_layout_mermaid(""), Err(MermaidError::EmptyInput));
    assert_eq!(
        parse_and_layout_mermaid("  \n%% only comments\n  "),
        Err(MermaidError::EmptyInput)
    );
    assert!(matches!(
        parse_and_layout_mermaid("pie title Pets\n \"Dogs\" : 50"),
        Err(MermaidError::UnsupportedDiagram { .. })
    ));
    assert_eq!(
        parse_and_layout_mermaid("flowchart TD\n%% empty body"),
        Err(MermaidError::NoContent)
    );

    // Partial/malformed lines inside valid header degrade gracefully without panicking.
    let partial = "flowchart TD\n  --> \n  A[Unclosed\n  B[Valid] --> C[Target]\n  D ---";
    let g = parse_and_layout_mermaid(partial).expect("graceful partial flowchart");
    assert!(g.nodes.iter().any(|n| n.id == "B"));
    assert!(g.nodes.iter().any(|n| n.id == "C"));
    assert_graph_invariants(&g);
}

#[test]
fn mermaid_fuzz_property_never_panics() {
    let mut rng = SplitMix64::new(0xDEAD_BEEF_9876_5432);
    let headers = [
        "flowchart TD\n",
        "flowchart LR\n",
        "flowchart BT\n",
        "flowchart RL\n",
        "sequenceDiagram\n",
        "stateDiagram-v2\n",
    ];
    let tokens = [
        "A",
        "B",
        "C",
        "[*]",
        "node-1",
        "日本語",
        "[Label]",
        "(Round)",
        "{Decision}",
        "([Pill])",
        "((Circle))",
        " --> ",
        " -.-> ",
        " ==> ",
        " -->|ok| ",
        " -- text --> ",
        "->>",
        "-->>",
        ": message",
        " & ",
        ";",
        "\n",
        "subgraph X\n",
        "end\n",
        "state S {\n",
        "}\n",
        "%% comment\n",
        "\"quoted\"",
        "[unclosed",
    ];

    for _ in 0..250 {
        let mut src = String::from(*rng.choose(&headers));
        let count = (rng.next_u64() % 28) + 1;
        for _ in 0..count {
            src.push_str(rng.choose(&tokens));
        }
        if let Ok(graph) = parse_and_layout_mermaid(&src) {
            assert_graph_invariants(&graph);
        }
    }
}

#[test]
fn mermaid_serde_roundtrip() {
    let graph = parse_and_layout_mermaid("flowchart TD\nA[Input] -->|ok| B[Output]").unwrap();
    let json = serde_json::to_string(&graph).expect("serialize LayoutGraph");
    let decoded: LayoutGraph = serde_json::from_str(&json).expect("deserialize LayoutGraph");
    assert_eq!(graph, decoded);
}

// ===========================================================================
// Rich Markdown Integration & Backward Compatibility Tests (27..=31)
// ===========================================================================

#[test]
fn rich_blocks_detects_display_math_double_dollar_and_brackets() {
    let doc = concat!(
        "# Euler & Gauss\n\n",
        "Consider the identity:\n",
        "$$e^{i\\pi} + 1 = 0$$\n\n",
        "And the Gaussian integral:\n",
        "$$\n",
        "\\int_{-\\infty}^{\\infty} e^{-x^2}\\,dx = \\sqrt{\\pi}\n",
        "$$\n\n",
        "Bracket form:\n",
        "\\[\n",
        "\\frac{1}{2} + \\frac{1}{2} = 1\n",
        "\\]\n",
    );

    let blocks = split_rich_blocks(doc);
    let math_blocks: Vec<&RichBlock> = blocks
        .iter()
        .filter(|b| matches!(b, RichBlock::MathDisplay { .. }))
        .collect();

    assert_eq!(math_blocks.len(), 3);
    assert!(matches!(
        math_blocks[0],
        RichBlock::MathDisplay {
            source,
            closed: true,
            ..
        } if source == r"e^{i\pi} + 1 = 0"
    ));
    assert!(matches!(
        math_blocks[1],
        RichBlock::MathDisplay {
            source,
            closed: true,
            ..
        } if source.contains(r"\int_{-\infty}^{\infty}")
    ));
    assert!(matches!(
        math_blocks[2],
        RichBlock::MathDisplay {
            source,
            closed: true,
            ..
        } if source == r"\frac{1}{2} + \frac{1}{2} = 1"
    ));

    // Every detected display math block parses cleanly via parse_latex.
    for mb in math_blocks {
        if let RichBlock::MathDisplay { source, .. } = mb {
            let rendered = render_latex_unicode(source);
            assert!(!rendered.is_empty());
        }
    }
}

#[test]
fn rich_blocks_detects_mermaid_fences_and_preserves_other_fences() {
    let doc = concat!(
        "```mermaid\n",
        "flowchart LR\n",
        "  A --> B\n",
        "```\n\n",
        "```latex\n",
        "$$\n",
        "x^2 + y^2 = z^2\n",
        "$$\n",
        "```\n\n",
        "~~~Mermaid\n",
        "sequenceDiagram\n",
        "  A->>B: ping\n",
        "~~~\n",
    );

    let blocks = split_rich_blocks(doc);
    assert_eq!(blocks.len(), 3);

    match &blocks[0] {
        RichBlock::Mermaid {
            source,
            closed: true,
            ..
        } => {
            let layout = parse_and_layout_mermaid(source).expect("layout first mermaid block");
            assert_eq!(layout.kind, DiagramKind::Flowchart);
            assert_eq!(layout.nodes.len(), 2);
        }
        other => panic!("expected closed Mermaid block, got {other:?}"),
    }

    // `$$` inside a ```latex code fence MUST remain a normal CodeFence!
    assert!(matches!(
        &blocks[1],
        RichBlock::Markdown(b)
            if matches!(&b.kind, MarkdownBlockKind::CodeFence { language: Some(lang), closed: true, .. } if lang == "latex")
    ));

    match &blocks[2] {
        RichBlock::Mermaid {
            source,
            closed: true,
            ..
        } => {
            let layout = parse_and_layout_mermaid(source).expect("layout tilde mermaid block");
            assert_eq!(layout.kind, DiagramKind::Sequence);
        }
        other => panic!("expected closed tilde Mermaid block, got {other:?}"),
    }
}

#[test]
fn rich_blocks_streaming_unclosed_math_and_mermaid_promotion() {
    let unclosed_math = "Intro\n\n$$\n\\sum_{i=1}^n i";
    let blocks = split_rich_blocks(unclosed_math);
    assert_eq!(blocks.len(), 2);
    assert!(matches!(
        &blocks[1],
        RichBlock::MathDisplay { closed: false, .. }
    ));
    assert!(!blocks[1].is_closed());

    let closed_math = format!("{unclosed_math}\n$$\n");
    let blocks_closed = split_rich_blocks(&closed_math);
    assert!(matches!(
        &blocks_closed[1],
        RichBlock::MathDisplay { closed: true, .. }
    ));

    let unclosed_mermaid = "```mermaid\nflowchart TD\n  A --> B";
    let m_blocks = split_rich_blocks(unclosed_mermaid);
    assert_eq!(m_blocks.len(), 1);
    assert!(matches!(
        &m_blocks[0],
        RichBlock::Mermaid { closed: false, .. }
    ));

    let closed_mermaid = format!("{unclosed_mermaid}\n```\n");
    let m_closed = split_rich_blocks(&closed_mermaid);
    assert!(matches!(
        &m_closed[0],
        RichBlock::Mermaid { closed: true, .. }
    ));
}

#[test]
fn rich_blocks_streaming_monotonicity_prefix_property() {
    let doc = concat!(
        "# Streaming Rich Document\n\n",
        "Cost is $50 to $100, and inline $\\alpha^2 + \\beta^2$ works.\n\n",
        "$$\n",
        "\\int_0^1 x^2\\,dx = \\frac{1}{3}\n",
        "$$\n\n",
        "```mermaid\n",
        "flowchart TD\n",
        "  Start --> End\n",
        "```\n\n",
        "\\[\n",
        "\\begin{pmatrix} 1 & 0 \\\\ 0 & 1 \\end{pmatrix}\n",
        "\\]\n\n",
        "Done.\n",
    );

    let mut prev_frozen = 0usize;
    let mut prev_frozen_blocks: Vec<RichBlock> = Vec::new();

    for (idx, _) in doc.char_indices().chain(std::iter::once((doc.len(), '\0'))) {
        let prefix = &doc[..idx];
        let (frozen, tail) = split_rich_frozen_and_tail(prefix);
        assert!(prefix.is_char_boundary(frozen));
        assert_eq!(tail, &prefix[frozen..]);
        assert!(
            frozen >= prev_frozen,
            "frozen offset regressed from {prev_frozen} to {frozen} at len {idx}"
        );

        let re_parsed_prev = split_rich_blocks(&prefix[..prev_frozen]);
        assert_eq!(
            re_parsed_prev, prev_frozen_blocks,
            "previously frozen rich blocks mutated at prefix len {idx}"
        );

        prev_frozen = frozen;
        prev_frozen_blocks = split_rich_blocks(&prefix[..frozen]);
    }
}

#[test]
fn markdown_split_blocks_remains_100_percent_backward_compatible() {
    let doc = "$$\nx^2\n$$\n\n```mermaid\nflowchart TD\nA-->B\n```\n";
    let legacy_blocks = split_markdown_blocks(doc);
    assert_eq!(legacy_blocks.len(), 2);
    assert_eq!(legacy_blocks[0].kind, MarkdownBlockKind::Paragraph);
    assert!(matches!(
        &legacy_blocks[1].kind,
        MarkdownBlockKind::CodeFence {
            language: Some(lang),
            closed: true,
            ..
        } if lang == "mermaid"
    ));

    let (frozen, tail) = split_frozen_and_tail(doc);
    assert_eq!(frozen, doc.len());
    assert!(tail.is_empty());
}
