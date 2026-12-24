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

/// Source of every display math block in `doc`, with whether it was closed.
fn math_sources(doc: &str) -> Vec<(String, bool)> {
    split_rich_blocks(doc)
        .into_iter()
        .filter_map(|b| match b {
            RichBlock::MathDisplay { source, closed, .. } => Some((source, closed)),
            _ => None,
        })
        .collect()
}

fn block_texts(doc: &str) -> Vec<&str> {
    split_rich_blocks(doc)
        .iter()
        .map(|b| &doc[b.byte_range()])
        .collect()
}

#[test]
fn rich_blocks_promotes_display_math_in_indented_list_items() {
    let cases = [
        // The reported case.
        ("- item\n    $$\n    \\frac{a}{b}\n    $$", r"\frac{a}{b}"),
        ("- item\r\n    $$\r\n    x^2\r\n    $$\r\n", "x^2"),
        ("- a\n    - b\n        $$\n        x^2\n        $$\n", "x^2"),
        ("1. a\n   - b\n     \\[\n     x^2\n     \\]\n", "x^2"),
        ("10. a\n\n    $$x^2$$\n", "x^2"),
        ("- a\n  - b\n    - c\n\n      $$ x^2 $$\n", "x^2"),
        ("-\ta\n\t$$\n\tx^2\n\t$$\n", "x^2"),
        // Relative indentation of the body is kept, the list indentation is not.
        ("- a\n    $$\n    x\n\n      + y\n    $$", "x\n\n  + y"),
    ];
    for (doc, expected) in cases {
        assert_eq!(
            math_sources(doc),
            [(expected.to_owned(), true)],
            "input: {doc:?}"
        );
        // The slice of a nested block parses on its own, as the find view relies on.
        for block in split_rich_blocks(doc) {
            if matches!(block, RichBlock::MathDisplay { .. }) {
                assert_eq!(math_sources(block.as_str(doc)).len(), 1, "input: {doc:?}");
            }
        }
    }
}

#[test]
fn rich_blocks_keeps_list_text_around_nested_display_math() {
    let doc = "- a\n    - b\n      $$x^2$$\n      more b\n    - c\n- d\n";
    assert_eq!(
        block_texts(doc),
        [
            "- a\n    - b\n",
            "$$x^2$$\n",
            "      more b\n    - c\n",
            "- d\n",
        ]
    );
}

#[test]
fn rich_blocks_unclosed_nested_math_ends_with_its_list_item() {
    let streaming = "- a\n    $$\n    x^2 +";
    assert_eq!(math_sources(streaming), [("x^2 +".to_owned(), false)]);

    // A finished message gets no closing delimiter any more. Math at the top level is not affected.
    let finished = split_finished_rich_blocks(streaming);
    assert!(finished.iter().all(|b| matches!(b, RichBlock::Markdown(_))));
    for doc in ["- a\n    $$\n    x^2\n    $$", "$$\nx^2 +"] {
        assert_eq!(split_finished_rich_blocks(doc), split_rich_blocks(doc));
    }

    // The item is over, so the delimiter cannot be closed any more and the text stays as written.
    for doc in [
        "- a\n    $$\n    x^2\n\n- b\n\nAfter.\n",
        "- a\n  $$\n  x^2\n- b\n\nAfter.\n",
        "- a\n    \\[\n    x^2\n- b\n    \\]\n\nAfter.\n",
    ] {
        assert_eq!(math_sources(doc), [], "{doc:?}");
    }
}

#[test]
fn rich_blocks_prose_with_display_delimiters_never_opens_a_nested_block() {
    let docs = [
        "- Shell\n    - Special variables:\n      $$ is the PID, $! the last job\n    - Others",
        "- Shell\n  $$ is the PID, $! the last job\n- Others",
        // Still in the item at the end of the message.
        "- Shell\n\n    $$ is the PID, $! the last job",
        "- Shell\n    $$ is the PID\n    - Others",
        "- Shell\n    $$ is the PID\n\n    More about it",
        "1. Step\n\n    \\[Optional] Do this first\n\n2. Next step",
        "1. Step\n\n    \\[Optional] Do this first",
        "1. Step\n    \\[\n    costs $5",
        "- Shell\n    $$ is the PID\n    ```sh\n    echo $$\n    ```\n",
    ];
    for doc in docs {
        assert_eq!(math_sources(doc), [], "{doc:?}");
    }

    // The next formula is not affected.
    let doc = "- $$ is the PID\n  $$\n  x\n  $$\n- the PID is $$\n    \\[\n    y\n    \\]\n";
    assert_eq!(
        math_sources(doc),
        [("x".to_owned(), true), ("y".to_owned(), true)]
    );
}

#[test]
fn rich_blocks_formula_from_a_marker_line_does_not_swallow_later_items() {
    let docs = [
        "- Solve\n    - $$\n    x = 1\n    $$\n    - next item\n    - last item\n\nAfter.",
        "- Solve\n    - where $$\n    x = 1\n    $$\n    - next item\n\nAfter.",
        "- Solve\n\n    - $$\n    x = 1\n    $$\n\n      More.\n\n    - next item\n\nAfter.",
        "- $$\nx = 1\n$$\n- next item\n\nAfter.",
        // The other half of a delimiter whose item ended first.
        "- a\n  $$\n\nx = 1\n\n$$\n\nAfter.",
    ];
    for doc in docs {
        assert_eq!(math_sources(doc), [], "{doc:?}");
    }
}

#[test]
fn rich_blocks_inline_math_does_not_reach_into_the_next_list_item() {
    let text = [
        "- $$ is the PID\n- $$ again\n",
        "- a\n    $$ is the PID\n- b\n    $$ again\n",
        "> - \\[a] b\n> - c \\]\n",
        "    > - $$ a\n    > - b $$\n",
        "- $$ a\n    > ```\n    > $$\n",
    ];
    for doc in text {
        assert_eq!(find_math_spans(doc), [], "{doc:?}");
    }
    for doc in [
        "- $$\n  a\n  - b\n  $$\n- c",
        "- $$\n  a\n+ b\n  $$\n",
        "$$\na\n- b\n$$",
    ] {
        assert_eq!(find_math_spans(doc).len(), 1, "{doc:?}");
    }
}

#[test]
fn rich_blocks_keeps_lines_with_several_formulas_as_text() {
    for line in [
        "$$x = 1$$ or $$x = 2$$",
        r"\[x = 1\] or \[x = 2\]",
        "$$x$$ $$y$$",
    ] {
        for doc in [
            line.to_owned(),
            format!("- a\n  {line}\n"),
            format!("1. Roots:\n    {line}\n2. b\n"),
            // The second formula starts on the closing line of the first.
            format!("1. Roots:\n    $$\n    y\n    $$ or {line}\n"),
        ] {
            assert_eq!(math_sources(&doc), [], "input: {doc:?}");
        }
    }
    // An escaped delimiter does not end the formula.
    assert_eq!(
        math_sources(r"$$a \$$ b$$"),
        [(r"a \$$ b".to_owned(), true)]
    );
}

#[test]
fn rich_blocks_reads_formula_lines_with_too_little_indentation() {
    let closed = [
        "1. Solve:\n\n    $$\nx = 1\n    $$\n\n2. Next\n",
        "1. Solve:\n    $$\n  x = 1\n    $$\n2. Next\n",
        "- a\n    - b\n      \\[\nx = 1\n\\]\n",
        "- a\n    - b\n      \\[\n  x = 1 \\]\n    - c\n",
    ];
    for doc in closed {
        assert_eq!(math_sources(doc), [("x = 1".to_owned(), true)], "{doc:?}");
    }

    // Without a closing delimiter in the same paragraph the lines stay list text.
    let text = [
        "- a\n    $$\nx = 1\n\nAfter.\n",
        "- a\n    $$\nx = 1\n- b\n",
        "- a\n    $$\n- b\n",
    ];
    for doc in text {
        assert_eq!(math_sources(doc), [], "{doc:?}");
    }

    // While the message streams, the delimiter can still arrive.
    assert_eq!(
        math_sources("- a\n    $$\nx = 1"),
        [("x = 1".to_owned(), false)]
    );
    let doc = "- a\n    $$\n    x\n\n    y\nlazy\n\n- b\n";
    assert_eq!(math_sources(doc), []);
}

#[test]
fn rich_blocks_leaves_non_display_dollars_in_lists_alone() {
    let cases = [
        // Fenced and indented code inside list items.
        "- a\n    ```latex\n    $$\n    x\n    $$\n    ```\n- b\n",
        "- a\n    - ```latex\n      $$\n      x\n      $$\n      ```\n",
        "- a\n\n          $$x$$\n",
        // Expressions that start after other text on the line: the last line closes them.
        "- a\n    - where $$\n      x\n      $$\n    - c\n",
        "- where $$\n  x\n  $$\n- b\n",
        "- $$\n  x\n  $$\n- b\n",
        // Indented text outside any list.
        "para\n    $$\n    x\n    $$\n",
    ];
    for doc in cases {
        assert_eq!(math_sources(doc), [], "input: {doc:?}");
    }

    // A delimiter in a code span is not an opener, so the display math after it still is.
    let doc = "- write `$$` first\n    $$\n    x\n    $$\n";
    assert_eq!(math_sources(doc), [("x".to_owned(), true)]);

    // List state does not leak past a top-level fence or into top-level math.
    let doc = "- a\n```text\n- $$\n```\n$$\nx\n$$\n";
    assert_eq!(math_sources(doc), [("x".to_owned(), true)]);
}

#[test]
fn escape_math_fences_changes_only_delimiters_that_would_open_a_fence() {
    let cases = [
        ("> $$x^2 +", "> \\$\\$x^2 +"),
        (
            "> - a\n>   - b\n>\n>     $$\n>     x",
            "> - a\n>   - b\n>\n>     \\$\\$\n>     x",
        ),
        ("- $$x^2 +\r\n  y", "- \\$\\$x^2 +\r\n  y"),
        ("- a\n  > $$x\n- b", "- a\n  > \\$\\$x\n- b"),
        ("- > $$x^2 +", "- > \\$\\$x^2 +"),
        ("$$ is the PID", "\\$\\$ is the PID"),
        ("- a\n    $$ b\nlazy", "- a\n    \\$\\$ b\nlazy"),
        (
            "- where $$\n  x\n  $$ and y",
            "- where $$\n  x\n  \\$\\$ and y",
        ),
        ("- a\n\n    - $$x +", "- a\n\n    - \\$\\$x +"),
        ("a\n1.\n      - $$x", "a\n1.\n      - \\$\\$x"),
    ];
    for (input, expected) in cases {
        assert_eq!(escape_math_fences(input), expected, "input: {input:?}");
    }
    let unchanged = [
        "> $$x^2$$ holds",
        "> costs $5 or $$6",
        "> ```sh\n> $$\n> ```\n> a",
        "> a\n>\n>     $$ in code",
        "- a\n  ```\n  $$\n  ```",
        "a $$",
        "a\n\n    $$ in code",
        "- a\n\n      > $$ in code",
    ];
    for input in unchanged {
        assert_eq!(escape_math_fences(input), input);
    }
}

#[test]
fn rich_blocks_nested_math_streaming_never_unfreezes_text() {
    let docs = [
        "- a\n    - b\n      $$\n      x^2\n      $$\n      more\n    - c\n\n      \\[\n      y\n\nDone.\n",
        // Openers that later turn out to be list text.
        "- a\n    $$\nx = 1\n\nAfter.\n",
        // The spaces before the closing delimiter arrive before the delimiter does.
        "- a\n    $$\nx = 1\n    $$\n- b\n",
        "- a\n    $$\n    x\n    $$ or $$y$$\n- b\n",
        "- a\n    $$\n- b\n",
        // Text that turns into a formula late.
        "- a\n\n    $$\n    x\n\n    y\n\n    $$\n- b\n",
        "- a\n  $$ is the PID, $!\n\n  b\n  $$\n- c\n",
    ];
    for doc in docs {
        let mut prev = 0usize;
        for len in 0..=doc.len() {
            let (frozen, tail) = split_rich_frozen_and_tail(&doc[..len]);
            assert!(
                frozen >= prev,
                "regressed from {prev} to {frozen} at {len} in {doc:?}"
            );
            assert_eq!(tail, &doc[frozen..len]);
            prev = frozen;
        }
    }
}
