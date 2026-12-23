#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_core::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, MAX_MATH_DEPTH, MAX_MATH_INPUT_BYTES,
    MAX_MATRIX_CELLS, MAX_MERMAID_EDGES, MAX_MERMAID_INPUT_BYTES, MAX_MERMAID_NESTING,
    MAX_MERMAID_NODES, MarkdownBlockKind, MathNode, MathSegment, MatrixStyle, MermaidError,
    NodeShape, RichBlock, find_math_spans, parse_and_layout_mermaid, parse_latex,
    parse_latex_detailed, render_inline_math_unicode, render_latex_unicode, split_frozen_and_tail,
    split_inline_math, split_markdown_blocks, split_rich_blocks, split_rich_frozen_and_tail,
};

mod math;
mod mermaid;
mod rich_blocks;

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
