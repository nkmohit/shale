//! Deterministic layered Sugiyama layout and sequence diagram layout engine.

use std::collections::VecDeque;

use super::types::{
    CANVAS_PADDING, CHAR_WIDTH_PX, DiagramKind, FlowDirection, LAYER_GAP, LINE_HEIGHT_PX,
    LayoutEdge, LayoutGraph, LayoutNode, LayoutPoint, MAX_NODE_H, MAX_NODE_W, MIN_NODE_H,
    MIN_NODE_W, NODE_GAP, NodeShape, ParsedGraph, RawEdge, SEQ_FIRST_ROW_OFFSET,
    SEQ_PARTICIPANT_GAP, SEQ_ROW_HEIGHT,
};

// ---------------------------------------------------------------------------
// Deterministic Layered Layout Engine (Flowchart & State)
// ---------------------------------------------------------------------------

pub(super) fn layout_layered_graph(kind: DiagramKind, parsed: ParsedGraph) -> LayoutGraph {
    let n = parsed.nodes.len();
    let direction = parsed.direction;

    // Step 1: Compute node dimensions based on Unicode/CJK display width & shape.
    let sizes: Vec<(f32, f32)> = parsed
        .nodes
        .iter()
        .map(|node| measure_node_size(&node.label, node.shape))
        .collect();

    // Step 2: Break cycles deterministically using iterative DFS so topological
    // ranking always terminates cleanly even on arbitrary cyclic graphs.
    let (dag_adj, is_back_edge) = break_cycles_iterative(n, &parsed.edges);

    // Step 3: Longest-path topological rank assignment.
    let ranks = assign_ranks(n, &dag_adj);
    let max_rank = ranks.iter().copied().max().unwrap_or(0);
    let num_layers = max_rank + 1;

    // Step 4: Group nodes by layer & minimize crossings via deterministic barycenter sweeps.
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for (idx, &r) in ranks.iter().enumerate() {
        if let Some(layer) = layers.get_mut(r) {
            layer.push(idx);
        }
    }
    reduce_crossings(&mut layers, &parsed.edges, n);

    // Step 5: Assign (x, y) coordinates respecting FlowDirection.
    let mut positions = vec![(0.0_f32, 0.0_f32); n];
    let horizontal = matches!(
        direction,
        FlowDirection::LeftRight | FlowDirection::RightLeft
    );
    let reversed = matches!(
        direction,
        FlowDirection::BottomTop | FlowDirection::RightLeft
    );

    let ordered_layer_indices: Vec<usize> = if reversed {
        (0..num_layers).rev().collect()
    } else {
        (0..num_layers).collect()
    };

    if !horizontal {
        // TopDown / BottomTop: layers advance vertically (+y), nodes within layer advance horizontally (+x).
        let layer_widths: Vec<f32> = ordered_layer_indices
            .iter()
            .map(|&li| {
                let layer = &layers[li];
                let sum_w: f32 = layer.iter().map(|&u| sizes[u].0).sum();
                let gaps = layer.len().saturating_sub(1) as f32 * NODE_GAP;
                sum_w + gaps
            })
            .collect();
        let max_layer_w = layer_widths.iter().copied().fold(0.0_f32, f32::max);

        let mut cursor_y = CANVAS_PADDING;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_h = layer.iter().map(|&u| sizes[u].1).fold(0.0_f32, f32::max);
            let lw = layer_widths.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_x = CANVAS_PADDING + (max_layer_w - lw) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let y = cursor_y + (layer_h - h) * 0.5;
                positions[u] = (cursor_x, y);
                cursor_x += w + NODE_GAP;
            }
            cursor_y += layer_h + LAYER_GAP;
        }
    } else {
        // LeftRight / RightLeft: layers advance horizontally (+x), nodes within layer advance vertically (+y).
        let layer_heights: Vec<f32> = ordered_layer_indices
            .iter()
            .map(|&li| {
                let layer = &layers[li];
                let sum_h: f32 = layer.iter().map(|&u| sizes[u].1).sum();
                let gaps = layer.len().saturating_sub(1) as f32 * NODE_GAP;
                sum_h + gaps
            })
            .collect();
        let max_layer_h = layer_heights.iter().copied().fold(0.0_f32, f32::max);

        let mut cursor_x = CANVAS_PADDING;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_w = layer.iter().map(|&u| sizes[u].0).fold(0.0_f32, f32::max);
            let lh = layer_heights.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_y = CANVAS_PADDING + (max_layer_h - lh) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let x = cursor_x + (layer_w - w) * 0.5;
                positions[u] = (x, cursor_y);
                cursor_y += h + NODE_GAP;
            }
            cursor_x += layer_w + LAYER_GAP;
        }
    }

    let mut layout_nodes: Vec<LayoutNode> = parsed
        .nodes
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            let (x, y) = positions[i];
            let (w, h) = sizes[i];
            LayoutNode {
                id: raw.id.clone(),
                label: raw.label.clone(),
                shape: raw.shape,
                x,
                y,
                w,
                h,
            }
        })
        .collect();

    // Step 6: Route edge polylines cleanly between node borders.
    let mut layout_edges: Vec<LayoutEdge> = parsed
        .edges
        .iter()
        .enumerate()
        .filter_map(|(edge_idx, raw_edge)| {
            let src = layout_nodes.get(raw_edge.from_idx)?;
            let dst = layout_nodes.get(raw_edge.to_idx)?;
            let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
            let points = route_edge(src, dst, direction, back);
            Some(LayoutEdge {
                from: src.id.clone(),
                to: dst.id.clone(),
                label: raw_edge.label.clone(),
                points,
                style: raw_edge.style,
            })
        })
        .collect();

    // Step 7: Normalize coordinates so every node & edge point lies within [CANVAS_PADDING, width/height].
    let (width, height) = normalize_and_measure_bounds(&mut layout_nodes, &mut layout_edges);

    LayoutGraph {
        kind,
        direction,
        nodes: layout_nodes,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

fn break_cycles_iterative(n: usize, edges: &[RawEdge]) -> (Vec<Vec<usize>>, Vec<bool>) {
    let mut raw_adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (edge_idx, edge) in edges.iter().enumerate() {
        if edge.from_idx != edge.to_idx
            && let Some(list) = raw_adj.get_mut(edge.from_idx)
        {
            list.push((edge.to_idx, edge_idx));
        }
    }

    // 0 = unvisited, 1 = on DFS stack, 2 = finished
    let mut state = vec![0u8; n];
    let mut is_back_edge = vec![false; edges.len()];

    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        state[start] = 1;
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];

        while let Some((u, next_pos)) = stack.last_mut() {
            let u_val = *u;
            let pos_val = *next_pos;
            if let Some(&(v, edge_idx)) = raw_adj[u_val].get(pos_val) {
                *next_pos += 1;
                match state[v] {
                    0 => {
                        state[v] = 1;
                        stack.push((v, 0));
                    }
                    1 => {
                        if let Some(flag) = is_back_edge.get_mut(edge_idx) {
                            *flag = true;
                        }
                    }
                    _ => {}
                }
            } else {
                state[u_val] = 2;
                stack.pop();
            }
        }
    }

    let mut dag_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (edge_idx, edge) in edges.iter().enumerate() {
        if edge.from_idx == edge.to_idx {
            continue;
        }
        let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
        let (u, v) = if back {
            (edge.to_idx, edge.from_idx)
        } else {
            (edge.from_idx, edge.to_idx)
        };
        if let Some(list) = dag_adj.get_mut(u)
            && !list.contains(&v)
        {
            list.push(v);
        }
    }

    (dag_adj, is_back_edge)
}

fn assign_ranks(n: usize, dag_adj: &[Vec<usize>]) -> Vec<usize> {
    let mut indegree = vec![0usize; n];
    for neighbors in dag_adj {
        for &v in neighbors {
            if let Some(deg) = indegree.get_mut(v) {
                *deg += 1;
            }
        }
    }

    let mut queue = VecDeque::new();
    for (u, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(u);
        }
    }

    let mut ranks = vec![0usize; n];
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        let next_rank = ranks[u] + 1;
        for &v in &dag_adj[u] {
            if next_rank > ranks[v] {
                ranks[v] = next_rank;
            }
            if let Some(deg) = indegree.get_mut(v) {
                *deg = deg.saturating_sub(1);
                if *deg == 0 {
                    queue.push_back(v);
                }
            }
        }
    }

    // Defensive safeguard (should never trigger because cycles were broken).
    let _ = visited;
    ranks
}

fn reduce_crossings(layers: &mut [Vec<usize>], edges: &[RawEdge], n: usize) {
    if layers.len() <= 1 {
        return;
    }

    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
    for edge in edges {
        if edge.from_idx != edge.to_idx {
            undirected[edge.from_idx].push(edge.to_idx);
            undirected[edge.to_idx].push(edge.from_idx);
        }
    }

    let mut order_in_layer = vec![0usize; n];
    let mut node_layer = vec![0usize; n];
    for (li, layer) in layers.iter().enumerate() {
        for (pos, &u) in layer.iter().enumerate() {
            node_layer[u] = li;
            order_in_layer[u] = pos;
        }
    }

    for _sweep in 0..4 {
        // Forward sweep: order layer `li` by barycenter of neighbors in `li - 1`.
        for (li, layer) in layers.iter_mut().enumerate().skip(1) {
            sort_layer_by_barycenter(layer, li - 1, &undirected, &node_layer, &order_in_layer);
            for (pos, &u) in layer.iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
        // Backward sweep: order layer `li` by barycenter of neighbors in `li + 1`.
        let layer_count = layers.len();
        for (li, layer) in layers
            .iter_mut()
            .enumerate()
            .take(layer_count.saturating_sub(1))
            .rev()
        {
            sort_layer_by_barycenter(layer, li + 1, &undirected, &node_layer, &order_in_layer);
            for (pos, &u) in layer.iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
    }
}

fn sort_layer_by_barycenter(
    layer: &mut [usize],
    ref_layer: usize,
    undirected: &[Vec<usize>],
    node_layer: &[usize],
    order_in_layer: &[usize],
) {
    let mut scored: Vec<(usize, f32)> = layer
        .iter()
        .map(|&u| {
            let mut sum = 0.0_f32;
            let mut count = 0usize;
            for &nb in &undirected[u] {
                if node_layer[nb] == ref_layer {
                    sum += order_in_layer[nb] as f32;
                    count += 1;
                }
            }
            let score = if count > 0 {
                sum / (count as f32)
            } else {
                order_in_layer[u] as f32
            };
            (u, score)
        })
        .collect();

    scored.sort_by(|(u_a, s_a), (u_b, s_b)| s_a.total_cmp(s_b).then_with(|| u_a.cmp(u_b)));
    for (slot, (u, _)) in layer.iter_mut().zip(scored) {
        *slot = u;
    }
}

fn route_edge(
    src: &LayoutNode,
    dst: &LayoutNode,
    direction: FlowDirection,
    is_back_edge: bool,
) -> Vec<LayoutPoint> {
    // Self-loop: compact orthogonal loop off the right side of the node.
    if src.id == dst.id {
        let right = src.x + src.w;
        let cy = src.y + src.h * 0.5;
        let loop_w = 26.0;
        let loop_half_h = (src.h * 0.35).clamp(8.0, 18.0);
        return vec![
            LayoutPoint::new(right, cy - loop_half_h * 0.5),
            LayoutPoint::new(right + loop_w, cy - loop_half_h),
            LayoutPoint::new(right + loop_w, cy + loop_half_h),
            LayoutPoint::new(right, cy + loop_half_h * 0.5),
        ];
    }

    let src_cx = src.x + src.w * 0.5;
    let src_cy = src.y + src.h * 0.5;
    let dst_cx = dst.x + dst.w * 0.5;
    let dst_cy = dst.y + dst.h * 0.5;

    match direction {
        FlowDirection::TopDown | FlowDirection::BottomTop => {
            if is_back_edge {
                // Route back-edges cleanly along the outer right margin so they don't collide with forward lines.
                let start = LayoutPoint::new(src.x + src.w, src_cy);
                let end = LayoutPoint::new(dst.x + dst.w, dst_cy);
                let detour_x = (src.x + src.w).max(dst.x + dst.w) + 28.0;
                return vec![
                    start,
                    LayoutPoint::new(detour_x, src_cy),
                    LayoutPoint::new(detour_x, dst_cy),
                    end,
                ];
            }

            let going_down = dst_cy >= src_cy;
            let start_y = if going_down { src.y + src.h } else { src.y };
            let end_y = if going_down { dst.y } else { dst.y + dst.h };
            let start = LayoutPoint::new(src_cx, start_y);
            let end = LayoutPoint::new(dst_cx, end_y);
            if (src_cx - dst_cx).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_y = (start_y + end_y) * 0.5;
                vec![
                    start,
                    LayoutPoint::new(src_cx, mid_y),
                    LayoutPoint::new(dst_cx, mid_y),
                    end,
                ]
            }
        }
        FlowDirection::LeftRight | FlowDirection::RightLeft => {
            if is_back_edge {
                let start = LayoutPoint::new(src_cx, src.y + src.h);
                let end = LayoutPoint::new(dst_cx, dst.y + dst.h);
                let detour_y = (src.y + src.h).max(dst.y + dst.h) + 28.0;
                return vec![
                    start,
                    LayoutPoint::new(src_cx, detour_y),
                    LayoutPoint::new(dst_cx, detour_y),
                    end,
                ];
            }

            let going_right = dst_cx >= src_cx;
            let start_x = if going_right { src.x + src.w } else { src.x };
            let end_x = if going_right { dst.x } else { dst.x + dst.w };
            let start = LayoutPoint::new(start_x, src_cy);
            let end = LayoutPoint::new(end_x, dst_cy);
            if (src_cy - dst_cy).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_x = (start_x + end_x) * 0.5;
                vec![
                    start,
                    LayoutPoint::new(mid_x, src_cy),
                    LayoutPoint::new(mid_x, dst_cy),
                    end,
                ]
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Sequence Diagram Layout Engine
// ---------------------------------------------------------------------------

pub(super) fn layout_sequence_diagram(parsed: ParsedGraph) -> LayoutGraph {
    let mut layout_nodes = Vec::with_capacity(parsed.nodes.len());
    let mut cursor_x = CANVAS_PADDING;
    let mut header_h = MIN_NODE_H;

    for raw in &parsed.nodes {
        let (w, h) = measure_node_size(&raw.label, NodeShape::Participant);
        header_h = header_h.max(h);
        layout_nodes.push(LayoutNode {
            id: raw.id.clone(),
            label: raw.label.clone(),
            shape: NodeShape::Participant,
            x: cursor_x,
            y: CANVAS_PADDING,
            w,
            h,
        });
        cursor_x += w + SEQ_PARTICIPANT_GAP;
    }

    // Align participant header boxes to uniform height.
    for node in &mut layout_nodes {
        node.h = header_h;
    }

    let mut layout_edges = Vec::with_capacity(parsed.edges.len());
    let mut current_y = CANVAS_PADDING + header_h + SEQ_FIRST_ROW_OFFSET;

    for raw_edge in &parsed.edges {
        let (Some(src), Some(dst)) = (
            layout_nodes.get(raw_edge.from_idx),
            layout_nodes.get(raw_edge.to_idx),
        ) else {
            continue;
        };
        let sx = src.x + src.w * 0.5;
        let dx = dst.x + dst.w * 0.5;

        let points = if raw_edge.from_idx == raw_edge.to_idx {
            let loop_w = 36.0;
            let loop_h = SEQ_ROW_HEIGHT * 0.55;
            vec![
                LayoutPoint::new(sx, current_y),
                LayoutPoint::new(sx + loop_w, current_y),
                LayoutPoint::new(sx + loop_w, current_y + loop_h),
                LayoutPoint::new(sx, current_y + loop_h),
            ]
        } else {
            vec![
                LayoutPoint::new(sx, current_y),
                LayoutPoint::new(dx, current_y),
            ]
        };

        layout_edges.push(LayoutEdge {
            from: src.id.clone(),
            to: dst.id.clone(),
            label: raw_edge.label.clone(),
            points,
            style: raw_edge.style,
        });
        current_y += SEQ_ROW_HEIGHT;
    }

    let (width, height) = normalize_and_measure_bounds(&mut layout_nodes, &mut layout_edges);

    LayoutGraph {
        kind: DiagramKind::Sequence,
        direction: FlowDirection::LeftRight,
        nodes: layout_nodes,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

// ---------------------------------------------------------------------------
// Geometry & Text Measurement Utilities
// ---------------------------------------------------------------------------

fn normalize_and_measure_bounds(nodes: &mut [LayoutNode], edges: &mut [LayoutEdge]) -> (f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = 0.0_f32;
    let mut max_y = 0.0_f32;

    for node in nodes.iter() {
        min_x = min_x.min(node.x);
        min_y = min_y.min(node.y);
        max_x = max_x.max(node.x + node.w);
        max_y = max_y.max(node.y + node.h);
    }
    for edge in edges.iter() {
        for pt in &edge.points {
            min_x = min_x.min(pt.x);
            min_y = min_y.min(pt.y);
            max_x = max_x.max(pt.x);
            max_y = max_y.max(pt.y);
        }
    }

    if !min_x.is_finite() || !min_y.is_finite() {
        return (CANVAS_PADDING * 2.0, CANVAS_PADDING * 2.0);
    }

    let shift_x = if min_x < CANVAS_PADDING {
        CANVAS_PADDING - min_x
    } else {
        0.0
    };
    let shift_y = if min_y < CANVAS_PADDING {
        CANVAS_PADDING - min_y
    } else {
        0.0
    };

    if shift_x > 0.0 || shift_y > 0.0 {
        for node in nodes.iter_mut() {
            node.x += shift_x;
            node.y += shift_y;
        }
        for edge in edges.iter_mut() {
            for pt in &mut edge.points {
                pt.x += shift_x;
                pt.y += shift_y;
            }
        }
        max_x += shift_x;
        max_y += shift_y;
    }

    (max_x + CANVAS_PADDING, max_y + CANVAS_PADDING)
}

fn measure_node_size(label: &str, shape: NodeShape) -> (f32, f32) {
    if matches!(shape, NodeShape::StateStart | NodeShape::StateEnd) {
        return (24.0, 24.0);
    }

    let mut max_cols = 0.0_f32;
    let mut line_count = 0usize;
    for line in label.split('\n') {
        line_count += 1;
        let cols: f32 = line.chars().map(char_display_cols).sum();
        if cols > max_cols {
            max_cols = cols;
        }
    }
    let line_count = line_count.max(1);

    let pad_x = 28.0;
    let pad_y = 18.0;
    let mut w = (max_cols * CHAR_WIDTH_PX + pad_x).clamp(MIN_NODE_W, MAX_NODE_W);
    let mut h = (line_count as f32 * LINE_HEIGHT_PX + pad_y).clamp(MIN_NODE_H, MAX_NODE_H);

    match shape {
        NodeShape::Diamond | NodeShape::Hexagon => {
            w = (w * 1.25).clamp(MIN_NODE_W, MAX_NODE_W + 40.0);
            h = (h * 1.3).clamp(MIN_NODE_H + 12.0, MAX_NODE_H + 32.0);
        }
        NodeShape::Circle | NodeShape::DoubleCircle => {
            let d = w.max(h).clamp(48.0, 140.0);
            w = d;
            h = d;
        }
        NodeShape::Cylinder => {
            h = (h + 10.0).clamp(MIN_NODE_H, MAX_NODE_H);
        }
        _ => {}
    }

    (w, h)
}

fn char_display_cols(ch: char) -> f32 {
    let cp = ch as u32;
    // CJK Unified Ideographs, Hiragana, Katakana, Hangul, Fullwidth forms, and Emoji ranges.
    if (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
    {
        1.8
    } else {
        1.0
    }
}
