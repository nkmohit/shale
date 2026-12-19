use super::*;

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
