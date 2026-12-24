//! Layered layout: ranks, order within a rank, positions and edge routes.

use std::collections::VecDeque;

use super::graph::GroupedGraph;
use super::types::{
    CANVAS_PADDING, CHAR_WIDTH_PX, DiagramKind, EDGE_DETOUR, FORK_BAR_LENGTH, FORK_BAR_THICKNESS,
    FlowDirection, GROUP_PADDING, GROUP_TITLE_H, LAYER_GAP, LINE_HEIGHT_PX, LayoutEdge,
    LayoutGraph, LayoutGroup, LayoutNode, LayoutPoint, MAX_NODE_H, MAX_NODE_W, MIN_NODE_H,
    MIN_NODE_W, NODE_GAP, NodeShape,
};

// ---------------------------------------------------------------------------
// Deterministic Layered Layout Engine (Flowchart & State)
// ---------------------------------------------------------------------------

/// Edge between two siblings of one scope, as positions in that scope's child list.
type SiblingEdge = (usize, usize);

/// Lays out the graph scope by scope, innermost containers first. Each container is arranged
/// like a small diagram of its own and then takes part in its parent's layering as one box.
/// Containers therefore enclose exactly their members, and siblings never overlap.
pub(super) fn layout_layered_graph(kind: DiagramKind, parsed: GroupedGraph) -> LayoutGraph {
    let node_count = parsed.nodes.len();
    let item_count = node_count + parsed.containers.len();
    let direction = parsed.direction;
    let horizontal = matches!(
        direction,
        FlowDirection::LeftRight | FlowDirection::RightLeft
    );

    // Node dimensions follow Unicode/CJK display width & shape. Container sizes are filled in
    // as their contents are laid out.
    let mut rects: Vec<Rect> = parsed
        .nodes
        .iter()
        .map(|node| {
            let (mut w, mut h) = measure_node_size(&node.label, node.shape);
            if node.shape == NodeShape::StateFork && horizontal {
                // The bar lies across the flow direction.
                std::mem::swap(&mut w, &mut h);
            }
            Rect {
                w,
                h,
                ..Rect::default()
            }
        })
        .collect();
    rects.resize(item_count, Rect::default());

    // Scope 0 is the canvas and scope `1 + c` is container `c`.
    let scope_of = |item: usize| parsed.parents[item].map_or(0, |parent| parent - node_count + 1);
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); parsed.containers.len() + 1];
    let mut slot_in_scope = vec![0usize; item_count];
    for (item, slot) in slot_in_scope.iter_mut().enumerate() {
        let scope = scope_of(item);
        *slot = children[scope].len();
        children[scope].push(item);
    }

    // An edge between different groups constrains the two boxes that hold its ends inside the
    // innermost scope that contains both.
    let boxes_of_edges: Vec<(usize, usize)> = parsed
        .edges
        .iter()
        .map(|edge| sibling_boxes(&parsed.parents, edge.from_idx, edge.to_idx))
        .collect();
    let mut scope_edges: Vec<Vec<SiblingEdge>> = vec![Vec::new(); children.len()];
    let mut edge_slots = Vec::with_capacity(parsed.edges.len());
    for &(from_box, to_box) in &boxes_of_edges {
        let edges = &mut scope_edges[scope_of(from_box)];
        edge_slots.push(edges.len());
        edges.push((slot_in_scope[from_box], slot_in_scope[to_box]));
    }

    // Containers ordered from the outside in.
    let mut containers_by_depth: Vec<(usize, usize)> = (node_count..item_count)
        .map(|item| {
            let depth = std::iter::successors(parsed.parents[item], |&p| parsed.parents[p]).count();
            (depth, item)
        })
        .collect();
    containers_by_depth.sort_unstable();

    let mut back_edges: Vec<Vec<bool>> = vec![Vec::new(); children.len()];
    let inner_scopes = containers_by_depth
        .iter()
        .rev()
        .map(|&(_, item)| item - node_count + 1);
    for scope in inner_scopes.chain([0]) {
        let origin = if scope == 0 { CANVAS_PADDING } else { 0.0 };
        let sizes: Vec<(f32, f32)> = children[scope]
            .iter()
            .map(|&item| (rects[item].w, rects[item].h))
            .collect();
        let (positions, is_back_edge) =
            arrange_layers(&sizes, &scope_edges[scope], direction, origin);
        for (&item, &(x, y)) in children[scope].iter().zip(&positions) {
            rects[item].x = x;
            rects[item].y = y;
        }

        if scope > 0 {
            let container = node_count + scope - 1;
            let content_w = extent(children[scope].iter().map(|&item| rects[item].right()));
            let content_h = extent(children[scope].iter().map(|&item| rects[item].bottom()));

            // Leave room for back-edges and self-loops to run inside the border.
            let has_back_edge = is_back_edge.contains(&true);
            let has_self_loop = parsed
                .edges
                .iter()
                .any(|edge| edge.from_idx == edge.to_idx && scope_of(edge.from_idx) == scope);
            let detour = EDGE_DETOUR + 8.0;
            let pad_right = if has_self_loop || (has_back_edge && !horizontal) {
                detour
            } else {
                GROUP_PADDING
            };
            let pad_bottom = if has_back_edge && horizontal {
                detour
            } else {
                GROUP_PADDING
            };

            let title = &parsed.containers[scope - 1].title;
            let (title_w, title_h) = if title.is_empty() {
                (0.0, 0.0)
            } else {
                (
                    measure_node_size(title, NodeShape::Rectangle).0,
                    GROUP_TITLE_H,
                )
            };
            let spare_w = (title_w - (GROUP_PADDING + content_w + pad_right)).max(0.0);
            for &item in &children[scope] {
                rects[item].x += GROUP_PADDING + spare_w * 0.5;
                rects[item].y += GROUP_PADDING + title_h;
            }
            rects[container].w = GROUP_PADDING + content_w + pad_right + spare_w;
            rects[container].h = GROUP_PADDING + title_h + content_h + pad_bottom;
        }
        back_edges[scope] = is_back_edge;
    }

    // Positions so far are relative to the enclosing container.
    for &(_, container) in &containers_by_depth {
        let Rect { x, y, .. } = rects[container];
        for &item in &children[container - node_count + 1] {
            rects[item].x += x;
            rects[item].y += y;
        }
    }

    let item_id = |item: usize| match parsed.nodes.get(item) {
        Some(node) => node.id.clone(),
        None => parsed.containers[item - node_count].id.clone(),
    };
    let mut layout_edges: Vec<LayoutEdge> = parsed
        .edges
        .iter()
        .enumerate()
        .map(|(edge_idx, edge)| {
            let (from_box, to_box) = boxes_of_edges[edge_idx];
            let is_back_edge = back_edges[scope_of(from_box)][edge_slots[edge_idx]];
            let (src, dst) = (rects[edge.from_idx], rects[edge.to_idx]);
            let points = if edge.from_idx == edge.to_idx {
                route_self_loop(src)
            } else if from_box == to_box {
                route_to_enclosing_group(src, dst, edge.from_idx == from_box)
            } else {
                let boxes = (rects[from_box], rects[to_box]);
                route_edge(src, dst, boxes, direction, is_back_edge)
            };
            LayoutEdge {
                from: item_id(edge.from_idx),
                to: item_id(edge.to_idx),
                label: edge.label.clone(),
                points,
                style: edge.style,
            }
        })
        .collect();

    let mut layout_groups: Vec<LayoutGroup> = containers_by_depth
        .iter()
        .map(|&(_, item)| {
            let Rect { x, y, w, h } = rects[item];
            LayoutGroup {
                id: item_id(item),
                title: parsed.containers[item - node_count].title.clone(),
                parent: parsed.parents[item].map(item_id),
                members: children[item - node_count + 1]
                    .iter()
                    .filter_map(|&child| parsed.nodes.get(child).map(|node| node.id.clone()))
                    .collect(),
                x,
                y,
                w,
                h,
            }
        })
        .collect();

    let mut layout_nodes: Vec<LayoutNode> = parsed
        .nodes
        .iter()
        .zip(&rects)
        .map(|(raw, &Rect { x, y, w, h })| LayoutNode {
            id: raw.id.clone(),
            label: raw.label.clone(),
            shape: raw.shape,
            x,
            y,
            w,
            h,
        })
        .collect();

    // Normalize coordinates so everything lies within [CANVAS_PADDING, width/height].
    let (width, height) =
        normalize_and_measure_bounds(&mut layout_nodes, &mut layout_groups, &mut layout_edges);

    LayoutGraph {
        kind,
        direction,
        nodes: layout_nodes,
        groups: layout_groups,
        edges: layout_edges,
        width,
        height,
        truncated: parsed.truncated,
        warnings: parsed.warnings,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Rect {
    pub(super) x: f32,
    y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

impl Rect {
    fn right(self) -> f32 {
        self.x + self.w
    }

    fn bottom(self) -> f32 {
        self.y + self.h
    }

    fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

fn extent(ends: impl Iterator<Item = f32>) -> f32 {
    ends.fold(0.0_f32, f32::max)
}

/// Finds the sibling items that hold `a` and `b` in the innermost scope containing both. The
/// result is the same item twice when one end is the other or encloses it.
fn sibling_boxes(parents: &[Option<usize>], a: usize, b: usize) -> (usize, usize) {
    let chain = |item: usize| std::iter::successors(Some(item), |&i| parents[i]);
    for box_a in chain(a) {
        if let Some(box_b) = chain(b).find(|&box_b| parents[box_b] == parents[box_a]) {
            return (box_a, box_b);
        }
    }
    // Unreachable: the outermost items of both chains share the canvas as their scope.
    (a, b)
}

/// Assigns layered positions, starting at `origin`, to the boxes of one scope. Also reports
/// which edges run against the flow.
fn arrange_layers(
    sizes: &[(f32, f32)],
    edges: &[SiblingEdge],
    direction: FlowDirection,
    origin: f32,
) -> (Vec<(f32, f32)>, Vec<bool>) {
    let n = sizes.len();

    // Step 1: Break cycles deterministically using iterative DFS so topological
    // ranking always terminates cleanly even on arbitrary cyclic graphs.
    let (dag_adj, is_back_edge) = break_cycles_iterative(n, edges);

    // Step 2: Longest-path topological rank assignment.
    let ranks = assign_ranks(n, &dag_adj);
    let max_rank = ranks.iter().copied().max().unwrap_or(0);
    let num_layers = max_rank + 1;

    // Step 3: Group nodes by layer & minimize crossings via deterministic barycenter sweeps.
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for (idx, &r) in ranks.iter().enumerate() {
        if let Some(layer) = layers.get_mut(r) {
            layer.push(idx);
        }
    }
    reduce_crossings(&mut layers, edges, n);

    // Step 4: Assign (x, y) coordinates respecting FlowDirection.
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

        let mut cursor_y = origin;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_h = layer.iter().map(|&u| sizes[u].1).fold(0.0_f32, f32::max);
            let lw = layer_widths.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_x = origin + (max_layer_w - lw) * 0.5;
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

        let mut cursor_x = origin;
        for (pos_idx, &li) in ordered_layer_indices.iter().enumerate() {
            let layer = &layers[li];
            let layer_w = layer.iter().map(|&u| sizes[u].0).fold(0.0_f32, f32::max);
            let lh = layer_heights.get(pos_idx).copied().unwrap_or(0.0);
            let mut cursor_y = origin + (max_layer_h - lh) * 0.5;
            for &u in layer {
                let (w, h) = sizes[u];
                let x = cursor_x + (layer_w - w) * 0.5;
                positions[u] = (x, cursor_y);
                cursor_y += h + NODE_GAP;
            }
            cursor_x += layer_w + LAYER_GAP;
        }
    }

    (positions, is_back_edge)
}

fn break_cycles_iterative(n: usize, edges: &[SiblingEdge]) -> (Vec<Vec<usize>>, Vec<bool>) {
    let mut raw_adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (edge_idx, &(from, to)) in edges.iter().enumerate() {
        if from != to
            && let Some(list) = raw_adj.get_mut(from)
        {
            list.push((to, edge_idx));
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
    for (edge_idx, &(from, to)) in edges.iter().enumerate() {
        if from == to {
            continue;
        }
        let back = is_back_edge.get(edge_idx).copied().unwrap_or(false);
        let (u, v) = if back { (to, from) } else { (from, to) };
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

fn reduce_crossings(layers: &mut [Vec<usize>], edges: &[SiblingEdge], n: usize) {
    if layers.len() <= 1 {
        return;
    }

    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &(from, to) in edges {
        if from != to {
            undirected[from].push(to);
            undirected[to].push(from);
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

/// Compact orthogonal loop off the right side of a box.
fn route_self_loop(rect: Rect) -> Vec<LayoutPoint> {
    let right = rect.right();
    let (_, cy) = rect.center();
    let loop_w = 26.0;
    let loop_half_h = (rect.h * 0.35).clamp(8.0, 18.0);
    vec![
        LayoutPoint::new(right, cy - loop_half_h * 0.5),
        LayoutPoint::new(right + loop_w, cy - loop_half_h),
        LayoutPoint::new(right + loop_w, cy + loop_half_h),
        LayoutPoint::new(right, cy + loop_half_h * 0.5),
    ]
}

/// Connects a group and something inside it with a straight line to the group's right border.
fn route_to_enclosing_group(src: Rect, dst: Rect, src_is_group: bool) -> Vec<LayoutPoint> {
    let (_, y) = if src_is_group { dst } else { src }.center();
    vec![
        LayoutPoint::new(src.right(), y),
        LayoutPoint::new(dst.right(), y),
    ]
}

/// Routes an edge between two boxes. `src_box` and `dst_box` are the sibling boxes that hold
/// the ends (the ends themselves when both share a scope); bends are placed relative to those,
/// so a line turns in the gap between containers instead of inside one.
fn route_edge(
    src: Rect,
    dst: Rect,
    (src_box, dst_box): (Rect, Rect),
    direction: FlowDirection,
    is_back_edge: bool,
) -> Vec<LayoutPoint> {
    let (src_cx, src_cy) = src.center();
    let (dst_cx, dst_cy) = dst.center();

    match direction {
        FlowDirection::TopDown | FlowDirection::BottomTop => {
            if is_back_edge {
                // Route back-edges cleanly along the outer right margin so they don't collide with forward lines.
                let start = LayoutPoint::new(src.x + src.w, src_cy);
                let end = LayoutPoint::new(dst.x + dst.w, dst_cy);
                let detour_x = src_box.right().max(dst_box.right()) + EDGE_DETOUR;
                return vec![
                    start,
                    LayoutPoint::new(detour_x, src_cy),
                    LayoutPoint::new(detour_x, dst_cy),
                    end,
                ];
            }

            let going_down = dst_box.center().1 >= src_box.center().1;
            let start_y = if going_down { src.y + src.h } else { src.y };
            let end_y = if going_down { dst.y } else { dst.y + dst.h };
            let start = LayoutPoint::new(src_cx, start_y);
            let end = LayoutPoint::new(dst_cx, end_y);
            if (src_cx - dst_cx).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_y = if going_down {
                    (src_box.bottom() + dst_box.y) * 0.5
                } else {
                    (src_box.y + dst_box.bottom()) * 0.5
                };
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
                let detour_y = src_box.bottom().max(dst_box.bottom()) + EDGE_DETOUR;
                return vec![
                    start,
                    LayoutPoint::new(src_cx, detour_y),
                    LayoutPoint::new(dst_cx, detour_y),
                    end,
                ];
            }

            let going_right = dst_box.center().0 >= src_box.center().0;
            let start_x = if going_right { src.x + src.w } else { src.x };
            let end_x = if going_right { dst.x } else { dst.x + dst.w };
            let start = LayoutPoint::new(start_x, src_cy);
            let end = LayoutPoint::new(end_x, dst_cy);
            if (src_cy - dst_cy).abs() < 1.0 {
                vec![start, end]
            } else {
                let mid_x = if going_right {
                    (src_box.right() + dst_box.x) * 0.5
                } else {
                    (src_box.x + dst_box.right()) * 0.5
                };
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
// Geometry & Text Measurement Utilities
// ---------------------------------------------------------------------------

pub(super) fn normalize_and_measure_bounds(
    nodes: &mut [LayoutNode],
    groups: &mut [LayoutGroup],
    edges: &mut [LayoutEdge],
) -> (f32, f32) {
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
    for group in groups.iter() {
        min_x = min_x.min(group.x);
        min_y = min_y.min(group.y);
        max_x = max_x.max(group.x + group.w);
        max_y = max_y.max(group.y + group.h);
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
        for group in groups.iter_mut() {
            group.x += shift_x;
            group.y += shift_y;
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

pub(super) fn measure_node_size(label: &str, shape: NodeShape) -> (f32, f32) {
    if matches!(shape, NodeShape::StateStart | NodeShape::StateEnd) {
        return (24.0, 24.0);
    }
    if shape == NodeShape::StateFork {
        return (FORK_BAR_LENGTH, FORK_BAR_THICKNESS);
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
