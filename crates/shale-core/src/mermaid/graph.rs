//! The parsed diagram before layout, with its nested groups.

use std::collections::BTreeMap;

use super::text::{normalize_label, truncate_label};
use super::types::{
    EdgeStyle, FlowDirection, MAX_MERMAID_EDGES, MAX_MERMAID_NESTING, MAX_MERMAID_NODES, NodeShape,
};

// ---------------------------------------------------------------------------
// Intermediate Parsed Graph Representation
// ---------------------------------------------------------------------------

pub(super) struct RawNode {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) shape: NodeShape,
    /// Innermost group that mentions this node (index into [`ParsedGraph::groups`]).
    group: Option<usize>,
}

pub(super) struct RawGroup {
    pub(super) id: String,
    /// Explicit title from the source; `None` falls back to the label or id.
    pub(super) title: Option<String>,
    parent: Option<usize>,
}

pub(super) struct RawEdge {
    pub(super) from_idx: usize,
    pub(super) to_idx: usize,
    pub(super) label: Option<String>,
    pub(super) style: EdgeStyle,
}

pub(super) struct ParsedGraph {
    pub(super) direction: FlowDirection,
    pub(super) nodes: Vec<RawNode>,
    node_index: BTreeMap<String, usize>,
    pub(super) groups: Vec<RawGroup>,
    group_index: BTreeMap<String, usize>,
    /// Group that receives new nodes at each open block level (at most
    /// [`MAX_MERMAID_NESTING`] entries).
    pub(super) open_blocks: Vec<Option<usize>>,
    /// Open blocks beyond [`MAX_MERMAID_NESTING`]; their content is skipped.
    overflow_blocks: usize,
    pub(super) edges: Vec<RawEdge>,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
}

impl ParsedGraph {
    pub(super) fn new(direction: FlowDirection) -> Self {
        Self {
            direction,
            nodes: Vec::new(),
            node_index: BTreeMap::new(),
            groups: Vec::new(),
            group_index: BTreeMap::new(),
            open_blocks: Vec::new(),
            overflow_blocks: 0,
            edges: Vec::new(),
            truncated: false,
            warnings: Vec::new(),
        }
    }

    pub(super) fn ensure_node(
        &mut self,
        id: &str,
        label: Option<&str>,
        shape: Option<NodeShape>,
        default_shape: NodeShape,
    ) -> Option<usize> {
        self.ensure_node_with_exact_id(truncate_label(id.trim()), label, shape, default_shape)
    }

    /// Like [`Self::ensure_node`] for an id that is already bounded, so that a suffix added by
    /// the parser is never truncated away.
    pub(super) fn ensure_node_with_exact_id(
        &mut self,
        clean_id: String,
        label: Option<&str>,
        shape: Option<NodeShape>,
        default_shape: NodeShape,
    ) -> Option<usize> {
        if clean_id.is_empty() {
            return None;
        }
        let current_group = self.current_group();
        if let Some(&idx) = self.node_index.get(&clean_id) {
            // As in Mermaid, a node belongs to the first group that mentions it, and a group
            // nested inside that one may still claim it.
            let claimed_by = self.nodes.get(idx).and_then(|node| node.group);
            let claims_node = current_group.is_some_and(|group| {
                claimed_by.is_none_or(|owner| self.group_encloses(owner, group))
            });
            if let Some(node) = self.nodes.get_mut(idx) {
                if let Some(lbl) = label {
                    let normalized = normalize_label(lbl);
                    if !normalized.is_empty() {
                        node.label = normalized;
                    }
                }
                if let Some(sh) = shape {
                    node.shape = sh;
                }
                if claims_node {
                    node.group = current_group;
                }
            }
            return Some(idx);
        }

        if !self.has_node_budget() {
            return None;
        }

        let idx = self.nodes.len();
        let final_label = match label {
            Some(l) if !l.trim().is_empty() => normalize_label(l),
            _ => clean_id.clone(),
        };
        self.nodes.push(RawNode {
            id: clean_id.clone(),
            label: final_label,
            shape: shape.unwrap_or(default_shape),
            group: current_group,
        });
        self.node_index.insert(clean_id, idx);
        Some(idx)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.groups.is_empty()
    }

    /// Checks the budget shared by nodes and groups, recording the truncation when it is spent.
    fn has_node_budget(&mut self) -> bool {
        if self.nodes.len() + self.groups.len() < MAX_MERMAID_NODES {
            return true;
        }
        if !self.truncated {
            self.truncated = true;
            self.warnings.push(format!(
                "diagram exceeded {MAX_MERMAID_NODES} nodes and was truncated"
            ));
        }
        false
    }

    pub(super) fn current_group(&self) -> Option<usize> {
        self.open_blocks.last().copied().flatten()
    }

    /// Whether `outer` is a strict ancestor of `inner`.
    fn group_encloses(&self, outer: usize, inner: usize) -> bool {
        let mut cursor = self.groups[inner].parent;
        while let Some(group) = cursor {
            if group == outer {
                return true;
            }
            cursor = self.groups[group].parent;
        }
        false
    }

    /// Enters a `subgraph` / composite `state` block. An empty `id` gets a generated one, and
    /// an id that was already declared reopens that group.
    pub(super) fn open_group(&mut self, id: &str, title: Option<&str>) {
        if self.open_blocks.len() >= MAX_MERMAID_NESTING {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "block nesting exceeded {MAX_MERMAID_NESTING} levels"
                ));
            }
            self.overflow_blocks += 1;
            return;
        }

        let parent = self.current_group();
        let mut clean_id = truncate_label(id.trim());
        if clean_id.is_empty() {
            clean_id = format!("subGraph{}", self.groups.len());
        }
        let title = title.map(normalize_label);
        let group = if let Some(&existing) = self.group_index.get(&clean_id) {
            if title.is_some() {
                self.groups[existing].title = title;
            }
            Some(existing)
        } else if self.has_node_budget() {
            let idx = self.groups.len();
            self.groups.push(RawGroup {
                id: clean_id.clone(),
                title,
                parent,
            });
            self.group_index.insert(clean_id, idx);
            Some(idx)
        } else {
            // Out of budget: keep the block balanced and let its content join the parent.
            parent
        };
        self.open_blocks.push(group);
    }

    pub(super) fn close_group(&mut self) {
        if self.overflow_blocks > 0 {
            self.overflow_blocks -= 1;
        } else {
            self.open_blocks.pop();
        }
    }

    /// Whether the parser is inside a block that is nested too deeply to be kept.
    pub(super) fn is_skipping_content(&self) -> bool {
        self.overflow_blocks > 0
    }

    /// Number of group levels in the subtree rooted at `group`, including itself.
    fn group_height(&self, group: usize) -> usize {
        (0..self.groups.len())
            .filter_map(|candidate| {
                let mut levels = 1usize;
                let mut cursor = candidate;
                while cursor != group {
                    cursor = self.groups[cursor].parent?;
                    levels += 1;
                }
                Some(levels)
            })
            .max()
            .unwrap_or(1)
    }

    fn group_depth(&self, group: usize) -> usize {
        let mut depth = 1usize;
        let mut cursor = self.groups[group].parent;
        while let Some(parent) = cursor {
            depth += 1;
            cursor = self.groups[parent].parent;
        }
        depth
    }

    /// Turns the parsed source into the graph that is laid out.
    ///
    /// A statement can name a group before or after the block that declares it, so the parser
    /// records every mention as an ordinary node. Here those stand-ins are replaced by the
    /// group itself, which is what attaches edges to containers. A group without any members
    /// becomes a plain node, as in Mermaid.
    pub(super) fn resolve_groups(mut self, empty_group_shape: NodeShape) -> GroupedGraph {
        let stand_ins: Vec<Option<usize>> = self
            .groups
            .iter()
            .map(|group| self.node_index.get(&group.id).copied())
            .collect();

        // `subgraph outer` may list a group that is declared elsewhere: nest it there, unless
        // that would form a cycle or exceed the nesting bound.
        for (group, stand_in) in stand_ins.iter().enumerate() {
            let Some(new_parent) = stand_in.and_then(|node| self.nodes[node].group) else {
                continue;
            };
            let refines_parent = self.groups[group]
                .parent
                .is_none_or(|parent| self.group_encloses(parent, new_parent));
            if refines_parent
                && new_parent != group
                && !self.group_encloses(group, new_parent)
                && self.group_depth(new_parent) + self.group_height(group) <= MAX_MERMAID_NESTING
            {
                self.groups[group].parent = Some(new_parent);
            }
        }

        let mut group_of_stand_in = vec![None; self.nodes.len()];
        for (group, stand_in) in stand_ins.iter().enumerate() {
            if let Some(node) = *stand_in {
                group_of_stand_in[node] = Some(group);
            }
        }

        // A childless group is demoted to a node, so any group with a child stays a container.
        let mut is_container = vec![false; self.groups.len()];
        for (node, raw) in self.nodes.iter().enumerate() {
            if group_of_stand_in[node].is_none()
                && let Some(group) = raw.group
            {
                is_container[group] = true;
            }
        }
        for group in &self.groups {
            if let Some(parent) = group.parent {
                is_container[parent] = true;
            }
        }

        for (group, stand_in) in stand_ins.iter().enumerate() {
            let raw = &self.groups[group];
            let title = match (&raw.title, stand_in) {
                (Some(title), _) => title.clone(),
                (None, Some(node)) => self.nodes[*node].label.clone(),
                (None, None) => raw.id.clone(),
            };
            if !is_container[group] {
                let label = if title.is_empty() {
                    raw.id.clone()
                } else {
                    title.clone()
                };
                let demoted = RawNode {
                    id: raw.id.clone(),
                    label,
                    shape: empty_group_shape,
                    group: raw.parent,
                };
                if let Some(node) = *stand_in {
                    self.nodes[node] = demoted;
                    group_of_stand_in[node] = None;
                } else {
                    self.nodes.push(demoted);
                    group_of_stand_in.push(None);
                }
            }
            self.groups[group].title = Some(title.replace('\n', " "));
        }

        // Renumber into items: remaining nodes first, then containers.
        let node_count = group_of_stand_in.iter().filter(|g| g.is_none()).count();
        let mut container_item = vec![None; self.groups.len()];
        let mut next_item = node_count;
        for (group, _) in is_container.iter().enumerate().filter(|(_, c)| **c) {
            container_item[group] = Some(next_item);
            next_item += 1;
        }
        let item_of_group = |group: Option<usize>| group.and_then(|g| container_item[g]);

        let mut nodes = Vec::with_capacity(node_count);
        let mut parents = Vec::with_capacity(next_item);
        let mut item_of_node = Vec::with_capacity(self.nodes.len());
        for (raw, stand_in_for) in self.nodes.into_iter().zip(&group_of_stand_in) {
            if stand_in_for.is_some() {
                item_of_node.push(item_of_group(*stand_in_for));
            } else {
                item_of_node.push(Some(nodes.len()));
                parents.push(item_of_group(raw.group));
                nodes.push(raw);
            }
        }
        let mut containers = Vec::with_capacity(next_item - node_count);
        for (group, raw) in self.groups.into_iter().enumerate() {
            if is_container[group] {
                parents.push(item_of_group(raw.parent));
                containers.push(Container {
                    id: raw.id,
                    title: raw.title.unwrap_or_default(),
                });
            }
        }

        let edges = self
            .edges
            .into_iter()
            .filter_map(|edge| {
                Some(RawEdge {
                    from_idx: (*item_of_node.get(edge.from_idx)?)?,
                    to_idx: (*item_of_node.get(edge.to_idx)?)?,
                    ..edge
                })
            })
            .collect();

        GroupedGraph {
            direction: self.direction,
            nodes,
            containers,
            parents,
            edges,
            truncated: self.truncated,
            warnings: self.warnings,
        }
    }

    pub(super) fn add_edge(
        &mut self,
        from_idx: usize,
        to_idx: usize,
        label: Option<String>,
        style: EdgeStyle,
    ) {
        if self.edges.len() >= MAX_MERMAID_EDGES {
            if !self.truncated {
                self.truncated = true;
                self.warnings.push(format!(
                    "diagram exceeded {MAX_MERMAID_EDGES} edges and was truncated"
                ));
            }
            return;
        }
        let clean_label = label.map(|l| normalize_label(&l)).filter(|l| !l.is_empty());
        self.edges.push(RawEdge {
            from_idx,
            to_idx,
            label: clean_label,
            style,
        });
    }
}

pub(super) struct Container {
    pub(super) id: String,
    pub(super) title: String,
}

/// Parsed graph with every group mention resolved. An *item* is either a node (index into
/// `nodes`) or, from `nodes.len()` on, a container; edges and `parents` use item indices.
pub(super) struct GroupedGraph {
    pub(super) direction: FlowDirection,
    pub(super) nodes: Vec<RawNode>,
    pub(super) containers: Vec<Container>,
    /// Enclosing container item of each item. Acyclic and at most [`MAX_MERMAID_NESTING`] deep.
    pub(super) parents: Vec<Option<usize>>,
    pub(super) edges: Vec<RawEdge>,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
}
