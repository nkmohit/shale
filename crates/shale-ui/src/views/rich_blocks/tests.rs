use std::sync::Arc;

use gpui_kit::SharedString;
use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_rich_blocks};
use shale_core::math::{find_math_spans, parse_latex_detailed};
use shale_core::mermaid::parse_and_layout_mermaid;

use super::cache::{
    BoundedGenCache, InlineMathCache, MathParseCache, MermaidLayoutCache,
    cached_parse_and_layout_mermaid, cached_parse_latex_detailed, render_inline_math_block,
};
use super::mermaid::{
    MERMAID_CANVAS_PAD_X, MERMAID_MIN_READABLE_SCALE, compute_mermaid_canvas_metrics,
};
use super::nested_content_tests::message_parts;
use super::{
    BlockProgress, RichPart, analyze_rich_blocks, looks_like_partial_formula,
    may_contain_rich_blocks, uuid_element_key,
};

#[test]
fn may_contain_rich_blocks_detects_all_math_triggers() {
    let math_cases = [
        "Inline $x^2 + y^2 = z^2$ equation",
        "Single dollar $a$",
        "Display $$\n\\frac{a}{b}\n$$",
        "Single-line display $$E = mc^2$$",
        "Unclosed streaming display $$\n\\sum_{i=1}^n i",
        r"Bracket display \[x^2 + 1 = 0\]",
        "Multi-line bracket display:\n\\[\n\\int_0^1 x\\,dx\n\\]",
        r"Unclosed streaming bracket \[\alpha + \beta",
        r"Inline paren math \(a^2 + b^2 = c^2\)",
        r"Nested prose with \(x\) and text",
    ];

    for case in math_cases {
        assert!(
            may_contain_rich_blocks(case),
            "fast-reject guard must detect math trigger in: {case:?}"
        );
    }
}

#[test]
fn may_contain_rich_blocks_detects_mermaid_fences_case_insensitively() {
    let mermaid_cases = [
        "```mermaid\nflowchart TD\nA --> B\n```",
        "```MERMAID\nsequenceDiagram\nAlice->>Bob: Hi\n```",
        "```MeRmAiD\nstateDiagram-v2\n[*] --> Idle\n```",
        "~~~mermaid\nflowchart LR\nX --> Y\n~~~",
        "~~~MERMAID\nflowchart LR\nX --> Y\n~~~",
        "~~~~Mermaid\nflowchart TD\nA --> B\n~~~~",
        "````mermaid\nflowchart TD\nA --> B",
        "   ```   MerMaid\nflowchart TD\nA --> B\n   ```",
        "Intro paragraph\n\n```mermaid\nflowchart TD\nStart --> End",
    ];

    for case in mermaid_cases {
        assert!(
            may_contain_rich_blocks(case),
            "fast-reject guard must detect Mermaid fence in: {case:?}"
        );
    }
}

#[test]
fn may_contain_rich_blocks_fast_skips_plain_markdown() {
    let plain_cases = [
        "",
        "Hello, world!",
        "# Heading 1\n\nA paragraph with **bold**, *italic*, and [a link](https://example.com).",
        "- item 1\n- item 2\n  - nested\n\n> blockquote line",
        "| Col A | Col B |\n| ----- | ----- |\n| 1     | 2     |",
        "Inline `code_span()` and ``double backticks`` mentioning mermaid.",
        "Here is Rust:\n\n```rust\nfn main() {\n    println!(\"hello\");\n}\n```",
        "Tilde code fence:\n\n~~~python\ndef fib(n):\n    return n if n < 2 else fib(n - 1) + fib(n - 2)\n~~~",
        r"Windows paths C:\Users\dev\notes.md and escaped \*asterisks\* or \n sequences.",
        "We discussed Mermaid diagrams in prose without any fenced code block.",
        "Strikethrough ~~deleted~~ text mentioning mermaid.",
        "Just a backslash at end \\",
        "Brackets [not math] and parens (not math) without backslash prefix.",
    ];

    for case in plain_cases {
        assert!(
            !may_contain_rich_blocks(case),
            "fast-reject guard must fast-skip plain Markdown: {case:?}"
        );
    }
}

#[test]
fn may_contain_rich_blocks_has_zero_false_negatives_against_parsers() {
    let corpus = [
        "",
        "Plain prose message with **formatting**.",
        "```rust\nlet x = 42;\n```",
        "```mermaid\nflowchart TD\nA-->B\n```",
        "```MERMAID\nflowchart LR\nA-->B\n```",
        "~~~mErMaId\nstateDiagram-v2\n[*]-->S1\n~~~",
        "```mermaid\nflowchart TD\nA-->B",
        "Inline $x + 1$ in prose",
        "Multiple $a$ and $b$ spans",
        "Display $$\\frac{1}{2}$$",
        "Display\n$$\n\\sum_{k=1}^{n} k\n$$",
        "Unclosed display\n$$\n\\alpha + \\beta",
        "Bracket display \\[a^2 + b^2 = c^2\\]",
        "Multi-line bracket\n\\[\nE = mc^2\n\\]",
        "Unclosed bracket\n\\[\n\\sqrt{2}",
        "Inline paren \\(x + y\\)",
        "Currency $100 and $200",
        "Escaped \\$100 and \\\\[not math\\\\]",
        "Code with dollar:\n```bash\necho $HOME\n```",
        "Code with mermaid word:\n```text\nmermaid\n```",
        "Mixed prose, $x^2$, and\n```Mermaid\nflowchart TD\nA-->B\n```",
    ];

    for input in corpus {
        let blocks = split_rich_blocks(input);
        let has_rich_card = blocks
            .iter()
            .any(|b| matches!(b, RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. }));
        let has_inline_math = blocks.iter().any(|b| match b {
            RichBlock::Markdown(mb) if !matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) => {
                !find_math_spans(mb.as_str(input)).is_empty()
            }
            _ => false,
        });

        if has_rich_card || has_inline_math {
            assert!(
                may_contain_rich_blocks(input),
                "FALSE NEGATIVE: parser found rich content but guard returned false for: {input:?}"
            );
        }
    }
}

#[test]
fn block_progress_only_streams_while_the_message_does() {
    assert_eq!(BlockProgress::new(true, true).label_suffix(), "");
    assert_eq!(BlockProgress::new(true, false).label_suffix(), "");
    assert_eq!(
        BlockProgress::new(false, true).label_suffix(),
        " · streaming"
    );
    assert_eq!(
        BlockProgress::new(false, false).label_suffix(),
        " · unterminated"
    );
}

#[test]
fn partial_formula_check_separates_cut_off_math_from_prose() {
    for formula in [
        r"\frac{1}{x",
        "E = mc^2",
        "a_1 + a_2\n+ a_3",
        r"\text{total cost} = \$5",
        r"\begin{aligned} x &= 1 \\",
        r"x \in \{a, b",
        r"y = \text{number of",
    ] {
        assert!(looks_like_partial_formula(formula), "{formula:?}");
    }
    for prose in [
        "",
        "$ is a lot",
        "is a lot of money",
        "x = 1\n\nThe next paragraph is prose.",
        "a = $5 and more",
        "E = mc^2\nHere m is the mass and c is the speed of light in a vacuum.",
        "= process ID of the current shell",
        r"\frac{1}{x and the rest is prose",
        "x = 1 это формула",
    ] {
        assert!(!looks_like_partial_formula(prose), "{prose:?}");
    }
}

#[test]
fn quoted_display_math_stays_in_one_blockquote_without_stray_markers() {
    let content = "> **Theorem.**\n> $$\n> a^2 + b^2 = c^2\n> $$";
    let blocks = split_rich_blocks(content);
    assert!(
        matches!(
            blocks.as_slice(),
            [RichBlock::Markdown(mb)] if mb.kind == MarkdownBlockKind::Blockquote
        ),
        "expected a single blockquote, got {blocks:?}"
    );

    let (_, has_inline_math, rendered) =
        analyze_rich_blocks(content, &blocks, render_inline_math_block);
    assert!(has_inline_math);
    assert_eq!(
        rendered[0].as_ref().map(SharedString::as_ref),
        Some("> **Theorem.**\n> a² + b² = c²")
    );
}

fn markdown_after_first_card(content: &str) -> String {
    let mut parts = message_parts(content, false).into_iter();
    parts
        .by_ref()
        .find(|part| matches!(part, RichPart::Card(..)))
        .expect("no card");
    match parts.next() {
        Some(RichPart::Markdown(text)) => text,
        other => panic!("expected Markdown after the card, got {other:?}"),
    }
}

#[test]
fn markdown_after_nested_card_is_dedented_out_of_its_list() {
    let cases = [
        (
            "- a\n    - b\n      $$x$$\n      more\n    - c\n        - e\n- d\n",
            "more\n- c\n    - e\n\n- d\n",
        ),
        // Text directly below a formula continues it, however far it is indented.
        ("- a\n    $$x$$\n          more\n", "more\n"),
        // Code inside the item stays code, and so does code after the list.
        ("- a\n    $$x$$\n\n      code\n", "    code\n"),
        (
            "- a\n    $$x$$\n\nDone.\n\n    code\n",
            "Done.\n\n    code\n",
        ),
        // Not nested at all: unchanged.
        ("$$x$$\n    code\n", "    code\n"),
        // The item stays open after a paragraph line with too little indentation.
        ("- a\n    $$x$$\nlazy\n\n    more\n", "lazy\n\nmore\n"),
        ("- a\n\t$$x$$\n\n\tmore\n", "more\n"),
        // Math and diagrams indented up to three spaces are in the list, too.
        ("- a\n  $$x$$\n    - b\n", "  - b\n"),
        (
            "- a\n  ```mermaid\n  flowchart TD\n  ```\n    - b\n",
            "  - b\n",
        ),
    ];
    for (content, expected) in cases {
        assert_eq!(markdown_after_first_card(content), expected, "{content:?}");
    }
}

#[test]
fn uuid_element_key_is_deterministic_and_distinct() {
    let u1 = uuid::Uuid::now_v7();
    let u2 = uuid::Uuid::now_v7();
    assert_eq!(uuid_element_key(u1, 0), uuid_element_key(u1, 0));
    assert_ne!(uuid_element_key(u1, 0), uuid_element_key(u2, 0));
    assert_ne!(uuid_element_key(u1, 0), uuid_element_key(u1, 1));
    assert_ne!(uuid_element_key(u1, 1), uuid_element_key(u1, 2));
}

#[test]
fn bounded_gen_cache_promotes_hot_entries_and_enforces_cap() {
    let mut cache: BoundedGenCache<Box<str>, usize> = BoundedGenCache::new(4);
    assert_eq!(cache.max_entries(), 8);

    for i in 0..4 {
        cache.insert(format!("k{i}").into_boxed_str(), i);
    }
    assert_eq!(cache.len(), 4);

    // Insert 4 more to rotate k0..k3 into `previous`.
    for i in 4..8 {
        cache.insert(format!("k{i}").into_boxed_str(), i);
    }
    assert_eq!(cache.len(), 8);

    // Touch `k0` while in `previous` so it promotes to `current`.
    assert_eq!(cache.get_cloned("k0"), Some(0));

    // Insert many unique keys and verify strict entry bound is never exceeded.
    for i in 8..200 {
        cache.insert(format!("k{i}").into_boxed_str(), i);
        assert!(
            cache.len() <= cache.max_entries(),
            "cache length {} exceeded bound {}",
            cache.len(),
            cache.max_entries()
        );
    }
    assert!(cache.len() <= cache.max_entries());
}

#[test]
fn bounded_gen_cache_enforces_weight_budget_across_rotations_and_promotions() {
    let mut cache: BoundedGenCache<Box<str>, usize> = BoundedGenCache::with_weight_cap(16, 100);
    assert_eq!(cache.max_weight(), 200);

    // Two entries of weight 40 fit in `current` (weight 80 <= 100).
    cache.insert_weighted("a".into(), 1, 40);
    cache.insert_weighted("b".into(), 2, 40);
    assert_eq!(cache.retained_weight(), 80);

    // Third entry of weight 40 rotates `a,b` into `previous` and places `c` in `current`.
    cache.insert_weighted("c".into(), 3, 40);
    assert_eq!(cache.retained_weight(), 120);
    assert!(cache.retained_weight() <= cache.max_weight());

    // Promoting `a` from `previous` (40) into `current` (40) fits within 100 without rotating.
    assert_eq!(cache.get_cloned("a"), Some(1));
    assert_eq!(cache.retained_weight(), 120);

    // Entry exceeding `gen_weight_cap` is not admitted.
    cache.insert_weighted("huge".into(), 99, 101);
    assert_eq!(cache.get_cloned("huge"), None);
    assert_eq!(cache.retained_weight(), 120);

    // Cycling many weighted entries strictly enforces both generation and total weight caps.
    for i in 0..200 {
        let weight = 10 + (i % 70);
        cache.insert_weighted(format!("w{i}").into_boxed_str(), i, weight);
        assert!(
            cache.retained_weight() <= cache.max_weight(),
            "retained weight {} exceeded max {}",
            cache.retained_weight(),
            cache.max_weight()
        );
        assert!(cache.len() <= cache.max_entries());
    }

    cache.clear();
    assert_eq!(cache.len(), 0);
    assert_eq!(cache.retained_weight(), 0);
}

#[test]
fn math_parse_cache_hits_and_enforces_eviction_bound() {
    let mut cache = MathParseCache::with_gen_cap(4);
    let expr = r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}";
    let mut parse_calls = 0usize;

    let first = cache.get_or_parse_with(expr, |src| {
        parse_calls += 1;
        parse_latex_detailed(src)
    });
    let second = cache.get_or_parse_with(expr, |src| {
        parse_calls += 1;
        parse_latex_detailed(src)
    });

    assert_eq!(parse_calls, 1, "repeated render must hit math parse cache");
    assert!(Arc::ptr_eq(&first.parsed, &second.parsed));
    assert_eq!(first.unicode_label.as_ptr(), second.unicode_label.as_ptr());
    assert_eq!(cache.inner.len(), 1);

    // Thread-local helper also returns identical Arc allocation on repeated calls.
    let tl_first = cached_parse_latex_detailed(expr);
    let tl_second = cached_parse_latex_detailed(expr);
    assert!(Arc::ptr_eq(&tl_first.parsed, &tl_second.parsed));

    // Many unique expressions remain strictly bounded.
    for i in 0..64 {
        let unique = format!(r"x_{{{i}}} + \frac{{{i}}}{{2}}");
        let _ = cache.get_or_parse_with(&unique, parse_latex_detailed);
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }
    assert!(cache.inner.len() <= cache.inner.max_entries());
}

#[test]
fn mermaid_layout_cache_hits_valid_and_invalid_and_enforces_bound() {
    let mut cache = MermaidLayoutCache::with_gen_cap(4);
    let diagram = "flowchart TD\n    A[Start] --> B[End]";
    let mut layout_calls = 0usize;

    let first = cache.get_or_layout_with(diagram, |src| {
        layout_calls += 1;
        parse_and_layout_mermaid(src)
    });
    let second = cache.get_or_layout_with(diagram, |src| {
        layout_calls += 1;
        parse_and_layout_mermaid(src)
    });

    assert_eq!(
        layout_calls, 1,
        "repeated render must hit mermaid layout cache"
    );
    let g1 = first.expect("valid diagram should lay out");
    let g2 = second.expect("cached diagram should return Some");
    assert!(Arc::ptr_eq(&g1, &g2));

    // Malformed syntax is also memoized as `None` so it does not re-parse every frame.
    let bad = "not a valid diagram header";
    let mut bad_calls = 0usize;
    let b1 = cache.get_or_layout_with(bad, |src| {
        bad_calls += 1;
        parse_and_layout_mermaid(src)
    });
    let b2 = cache.get_or_layout_with(bad, |src| {
        bad_calls += 1;
        parse_and_layout_mermaid(src)
    });
    assert!(b1.is_none());
    assert!(b2.is_none());
    assert_eq!(bad_calls, 1, "malformed mermaid should not re-parse");

    // Thread-local helper returns identical Arc on repeated calls.
    let tl1 = cached_parse_and_layout_mermaid(diagram).expect("valid mermaid");
    let tl2 = cached_parse_and_layout_mermaid(diagram).expect("cached mermaid");
    assert!(Arc::ptr_eq(&tl1, &tl2));

    // Many unique diagrams stay strictly within the cap.
    for i in 0..48 {
        let unique = format!("flowchart LR\n    N{i}[Node {i}] --> M{i}[Out {i}]");
        let _ = cache.get_or_layout_with(&unique, parse_and_layout_mermaid);
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }
    assert!(cache.inner.len() <= cache.inner.max_entries());
}

#[test]
fn inline_math_cache_and_single_pass_block_analysis() {
    let mut cache = InlineMathCache::with_gen_cap(4);
    let content = concat!(
        "Plain prose paragraph without math.\n\n",
        "Inline formula $x^2 + y^2 = z^2$ here.\n\n",
        "```rust\nlet cost = \"$x$\";\n```\n\n",
        "Currency only: $50 and $100.\n"
    );
    let blocks = split_rich_blocks(content);

    // Verify `analyze_rich_blocks` inspects each non-code-fence Markdown block ONCE.
    let mut per_block_calls = 0usize;
    let mut cache_misses = 0usize;
    let (has_rich_card, has_inline_math, rendered) = analyze_rich_blocks(content, &blocks, |raw| {
        per_block_calls += 1;
        cache.get_or_render_with(raw, |s| {
            cache_misses += 1;
            render_inline_math_block(s)
        })
    });

    assert!(!has_rich_card);
    assert!(has_inline_math);
    // 3 non-code-fence blocks (plain, inline math, currency); code fence is skipped.
    assert_eq!(per_block_calls, 3);
    // Plain prose has no `$`, `\[`, or `\(` and bypasses the cache; only the 2 `$`-bearing blocks miss.
    assert_eq!(cache_misses, 2);
    assert_eq!(cache.inner.len(), 2);
    assert!(rendered.iter().flatten().count() == 1);

    // Second render pass hits cache for every block (zero misses).
    let (has_rich_2, has_inline_2, rendered_2) = analyze_rich_blocks(content, &blocks, |raw| {
        cache.get_or_render_with(raw, |s| {
            cache_misses += 1;
            render_inline_math_block(s)
        })
    });
    assert!(!has_rich_2);
    assert!(has_inline_2);
    assert_eq!(cache_misses, 2, "second render must hit inline math cache");
    let first_str = rendered.iter().flatten().next().expect("rendered math");
    let second_str = rendered_2.iter().flatten().next().expect("cached math");
    assert_eq!(first_str.as_ptr(), second_str.as_ptr());

    // Eviction bound holds under many unique inline math blocks.
    for i in 0..48 {
        let unique = format!("Value $\\alpha_{{{i}}}$ computed");
        let _ = cache.get_or_render_with(&unique, render_inline_math_block);
        assert!(cache.inner.len() <= cache.inner.max_entries());
    }
    assert!(cache.inner.len() <= cache.inner.max_entries());
}

#[test]
fn inline_math_block_renders_paren_delimiters_and_keeps_escaped_brackets() {
    let render = |raw: &str| {
        InlineMathCache::with_gen_cap(4).get_or_render_with(raw, render_inline_math_block)
    };
    assert_eq!(
        render(r"The area is \(\pi r^2\).").as_deref(),
        Some("The area is πr².")
    );
    // `None` leaves the block to the Markdown parser, which shows `[1]`.
    assert_eq!(render(r"See \[1\] for details."), None);
}

#[test]
fn mermaid_canvas_metrics_fit_narrow_and_medium_diagrams_without_scroll() {
    // Narrow diagram fits natively at 1.0 scale.
    let narrow = compute_mermaid_canvas_metrics(380.0, 140.0, Some(626.0));
    assert!((narrow.scale - 1.0).abs() < 1e-4);
    assert!((narrow.canvas_w - 380.0).abs() < 1e-3);
    assert!(!narrow.needs_horizontal_scroll);

    // Medium diagram (680px) inside a 900x600 chat card (626px inner -> 602px target)
    // scales smoothly above MERMAID_MIN_READABLE_SCALE (602/680 = 0.885) and fits cleanly.
    let medium = compute_mermaid_canvas_metrics(680.0, 160.0, Some(626.0));
    assert!(medium.scale >= MERMAID_MIN_READABLE_SCALE);
    assert!(medium.scale < 1.0);
    assert!((medium.canvas_w - 602.0).abs() < 0.5);
    assert!(!medium.needs_horizontal_scroll);
}

#[test]
fn mermaid_canvas_metrics_clamp_wide_diagrams_to_readable_scale_and_enable_scroll() {
    let demo_lr = concat!(
        "flowchart LR\n",
        "    Prompt([User Prompt]) --> Hybrid{Hybrid Search}\n",
        "    Hybrid -->|BM25| FTS[SQLite FTS5]\n",
        "    Hybrid -->|Cosine| Vec[Chunk Vectors]\n",
        "    FTS --> RRF[RRF Ranker]\n",
        "    Vec --> RRF\n",
        "    RRF --> Cite([Cited Context])"
    );
    let graph = parse_and_layout_mermaid(demo_lr).expect("demo LR flowchart lays out");
    assert!(
        graph.width > 800.0,
        "expected wide LR flowchart, got width {}",
        graph.width
    );

    // At 900x600 with sidebar open (626px card inner width -> 602px target), the diagram
    // stays at MERMAID_MIN_READABLE_SCALE and enables horizontal scrolling instead of
    // shrinking to illegible text.
    let narrow_w = crate::views::thread::estimate_thread_card_inner_width(900.0, false, false, 0.0);
    let narrow_metrics = compute_mermaid_canvas_metrics(graph.width, graph.height, Some(narrow_w));
    assert!((narrow_metrics.scale - MERMAID_MIN_READABLE_SCALE).abs() < 1e-4);
    assert!(narrow_metrics.needs_horizontal_scroll);
    assert!(narrow_metrics.canvas_w > narrow_w - MERMAID_CANVAS_PAD_X * 2.0);

    // At 1440x900 (758px card inner width -> 734px target), the demo diagram fits cleanly
    // without horizontal scrolling.
    let wide_w = crate::views::thread::estimate_thread_card_inner_width(1440.0, false, true, 0.0);
    let wide_metrics = compute_mermaid_canvas_metrics(graph.width, graph.height, Some(wide_w));
    assert!(wide_metrics.scale >= MERMAID_MIN_READABLE_SCALE);
    assert!(!wide_metrics.needs_horizontal_scroll);
    assert!(wide_metrics.canvas_w <= wide_w - MERMAID_CANVAS_PAD_X * 2.0 + 0.5);

    // Extra-wide diagrams clamp cleanly to MERMAID_MIN_READABLE_SCALE even on wide windows.
    let extra_wide = compute_mermaid_canvas_metrics(1800.0, 180.0, Some(wide_w));
    assert!((extra_wide.scale - MERMAID_MIN_READABLE_SCALE).abs() < 1e-4);
    assert!(extra_wide.needs_horizontal_scroll);
}

#[test]
fn estimate_thread_card_inner_width_accounts_for_side_panes_and_max_column() {
    let w_900_open =
        crate::views::thread::estimate_thread_card_inner_width(900.0, false, false, 0.0);
    let w_900_collapsed =
        crate::views::thread::estimate_thread_card_inner_width(900.0, true, false, 0.0);
    let w_1440 = crate::views::thread::estimate_thread_card_inner_width(1440.0, false, true, 0.0);
    let w_with_artifact =
        crate::views::thread::estimate_thread_card_inner_width(1440.0, false, false, 460.0);

    assert!((w_900_open - 626.0).abs() < 1.0, "got {w_900_open}");
    assert!(w_900_collapsed > w_900_open);
    assert!((w_1440 - 758.0).abs() < 1.0, "got {w_1440}");
    assert!(w_with_artifact < w_1440);
}

#[test]
fn rich_body_target_keys_arena_chunks_and_cards_without_collisions() {
    use super::RichBodyTarget;
    use gpui_kit::ElementId;
    use shale_core::{ArenaSessionId, MessageId};
    use std::collections::HashSet;

    let msg_id = MessageId::new();
    let msg_target = RichBodyTarget::Message {
        msg_id,
        row_ix: 3,
        workspace: None,
    };
    let expected_msg_chunk0: ElementId = ("msg-md", uuid_element_key(msg_id.as_uuid(), 0)).into();
    assert_eq!(msg_target.markdown_chunk_id(0), expected_msg_chunk0);
    assert_eq!(msg_target.card_id_suffix(1), "r3-b1");

    let sess_a = ArenaSessionId::new();
    let sess_b = ArenaSessionId::new();
    let mut chunk_ids = HashSet::new();
    let mut card_suffixes = HashSet::new();
    for session_id in [sess_a, sess_b] {
        for col_idx in 0..4 {
            let target = RichBodyTarget::ArenaColumn {
                session_id,
                col_idx,
            };
            let expected_chunk0: ElementId = (
                "arena-col-md",
                uuid_element_key(session_id.as_uuid(), col_idx as u64),
            )
                .into();
            assert_eq!(target.markdown_chunk_id(0), expected_chunk0);
            for chunk_idx in 0..4 {
                assert!(
                    chunk_ids.insert(target.markdown_chunk_id(chunk_idx)),
                    "duplicate chunk id for session={session_id:?}, col={col_idx}, chunk={chunk_idx}"
                );
            }
            for block_idx in 0..4 {
                let suffix = target.card_id_suffix(block_idx);
                assert_eq!(
                    suffix,
                    format!("arena-{}-c{col_idx}-b{block_idx}", session_id.as_uuid())
                );
                assert!(
                    card_suffixes.insert(suffix),
                    "duplicate card suffix for session={session_id:?}, col={col_idx}, block={block_idx}"
                );
            }
        }
    }
}
