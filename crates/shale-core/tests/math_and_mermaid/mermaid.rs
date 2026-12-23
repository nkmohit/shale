use super::*;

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
        "subgraph A [Title]\n",
        "subgraph B\n",
        " ----> ",
        " -..-> ",
        "--",
        "-.",
        "<",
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
            assert_groups_enclose_exactly_their_members(&graph);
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

type EdgeSummary<'a> = (&'a str, &'a str, Option<&'a str>, EdgeStyle);

fn edge_summaries(g: &LayoutGraph) -> Vec<EdgeSummary<'_>> {
    g.edges
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str(), e.label.as_deref(), e.style))
        .collect()
}

fn node_ids(g: &LayoutGraph) -> Vec<&str> {
    g.nodes.iter().map(|n| n.id.as_str()).collect()
}

fn find_group<'a>(g: &'a LayoutGraph, id: &str) -> &'a LayoutGroup {
    g.groups
        .iter()
        .find(|group| group.id == id)
        .unwrap_or_else(|| panic!("no group `{id}` in {:?}", g.groups))
}

#[test]
fn mermaid_flowchart_links_of_any_length() {
    let src = r#"
flowchart TD
  A[Start] ---> B[End]
  B ----> C
  C ===> D
  D -.-> E
  E -..-> F
"#;
    let graph = parse_and_layout_mermaid(src).expect("parse long links");
    assert_eq!(node_ids(&graph), ["A", "B", "C", "D", "E", "F"]);
    assert_eq!(
        edge_summaries(&graph),
        [
            ("A", "B", None, EdgeStyle::Solid),
            ("B", "C", None, EdgeStyle::Solid),
            ("C", "D", None, EdgeStyle::Thick),
            ("D", "E", None, EdgeStyle::Dashed),
            ("E", "F", None, EdgeStyle::Dashed),
        ]
    );
    assert_graph_invariants(&graph);
}

#[test]
fn mermaid_flowchart_link_operator_variants() {
    use EdgeStyle::{Dashed, Open, Solid, Thick};
    let one_way = [
        ("A --> B", None, Solid),
        ("A-->B", None, Solid),
        ("A --- B", None, Open),
        ("A ------ B", None, Open),
        ("A -.- B", None, Dashed),
        ("A -...- B", None, Dashed),
        ("A === B", None, Thick),
        ("A ====== B", None, Thick),
        ("A =====> B", None, Thick),
        ("A --x B", None, Solid),
        ("A --oB", None, Solid),
        ("A ----x B", None, Solid),
        ("A ---->|yes| B", Some("yes"), Solid),
        ("A -..->|\"a b\"| B", Some("a b"), Dashed),
        ("A -- yes ----> B", Some("yes"), Solid),
        ("A --yes--> B", Some("yes"), Solid),
        ("A -- yes ---- B", Some("yes"), Open),
        ("A -. yes ...-> B", Some("yes"), Dashed),
        ("A -. yes -.-> B", Some("yes"), Dashed),
        ("A -. wait... .-> B", Some("wait..."), Dashed),
        ("A == yes ====> B", Some("yes"), Thick),
        ("A -- \"yes\" --> B", Some("yes"), Solid),
        ("A -- \"x --> y\" --> B", Some("x --> y"), Solid),
    ];
    for (stmt, label, style) in one_way {
        let graph = parse_and_layout_mermaid(&format!("flowchart LR\n{stmt}")).unwrap();
        assert_eq!(node_ids(&graph), ["A", "B"], "{stmt}");
        assert_eq!(edge_summaries(&graph), [("A", "B", label, style)], "{stmt}");
    }

    for (stmt, label, style) in [
        ("A <----> B", None, Solid),
        ("A <-..-> B", None, Dashed),
        ("A <===> B", None, Thick),
        ("A o---o B", None, Solid),
        ("A x--x B", None, Solid),
        ("A <-- both ---> B", Some("both"), Solid),
    ] {
        let graph = parse_and_layout_mermaid(&format!("flowchart LR\n{stmt}")).unwrap();
        assert_eq!(
            edge_summaries(&graph),
            [("A", "B", label, style), ("B", "A", label, style)],
            "{stmt}"
        );
    }

    // `x` and `o` stay part of an id that touches the link.
    let graph = parse_and_layout_mermaid("flowchart LR\nbox--->foo---order --> my-node").unwrap();
    assert_eq!(node_ids(&graph), ["box", "foo", "order", "my-node"]);
    assert_eq!(graph.edges.len(), 3);
}

#[test]
fn mermaid_subgraphs_become_titled_containers_that_edges_attach_to() {
    let src = r#"
flowchart LR
  subgraph api [API Layer]
    A-->B
  end
  subgraph db ["DB"]
    C
  end
  api --> db
  B --> C
"#;
    // The same diagram with the group edge first: the ids are used before they are declared.
    let edge_first = r#"
flowchart LR
  api --> db
  subgraph api [API Layer]
    A-->B
  end
  subgraph db ["DB"]
    C
  end
  B --> C
"#;
    for src in [src, edge_first] {
        let graph = parse_and_layout_mermaid(src).expect("parse subgraphs");
        assert_eq!(node_ids(&graph), ["A", "B", "C"]);
        assert_eq!(graph.edges.len(), 3);
        assert_graph_invariants(&graph);
        assert_nodes_non_overlapping(&graph);
        assert_groups_enclose_exactly_their_members(&graph);

        let api = find_group(&graph, "api");
        let db = find_group(&graph, "db");
        assert_eq!((api.title.as_str(), db.title.as_str()), ("API Layer", "DB"));
        assert_eq!(api.members, ["A", "B"]);
        assert_eq!(db.members, ["C"]);

        let edge = graph.edges.iter().find(|e| e.from == "api").unwrap();
        assert_eq!(edge.to, "db");
        let (first, last) = (edge.points[0], edge.points[edge.points.len() - 1]);
        assert!((first.x - (api.x + api.w)).abs() < 0.01);
        assert!((last.x - db.x).abs() < 0.01);
        assert!(first.y > api.y && first.y < api.y + api.h);
        assert!(last.y > db.y && last.y < db.y + db.h);
    }
}

#[test]
fn mermaid_nested_subgraphs_membership_and_headings() {
    for direction in ["TD", "LR", "BT", "RL"] {
        let src = format!(
            r#"
flowchart {direction}
  In --> A
  subgraph outer [Outer]
    A --> B
    B --> A
    subgraph inner
      B --> C
      C --> C
    end
    listed
  end
  subgraph Free form title
    D
  end
  subgraph listed [Listed later]
    E
  end
  subgraph empty [Nothing here]
  end
  C --> D
  outer --> D
  outer --> B
  inner --> inner
  empty --> E
"#
        );
        let graph = parse_and_layout_mermaid(&src).expect("parse nested subgraphs");
        assert_graph_invariants(&graph);
        assert_nodes_non_overlapping(&graph);
        assert_groups_enclose_exactly_their_members(&graph);
        assert_eq!(graph.edges.len(), 10);

        assert_eq!(find_group(&graph, "outer").members, ["A"]);
        let inner = find_group(&graph, "inner");
        assert_eq!(inner.members, ["B", "C"]);
        assert_eq!(inner.parent.as_deref(), Some("outer"));
        assert_eq!(inner.title, "inner");
        let listed = find_group(&graph, "listed");
        assert_eq!(listed.parent.as_deref(), Some("outer"));
        assert!(graph.groups.iter().any(|g| g.title == "Free form title"));

        // A subgraph without members is an ordinary node.
        let empty = graph.nodes.iter().find(|n| n.id == "empty").unwrap();
        assert_eq!(empty.label, "Nothing here");
        assert_eq!(graph.groups.len(), 4);
    }
}

#[test]
fn mermaid_group_references_cannot_form_cycles_or_exceed_nesting() {
    let cyclic = "flowchart TD\nsubgraph a\n b\n X\nend\nsubgraph b\n a\n Y\nend\n\
                  subgraph c\n c --> Z\nend";
    let graph = parse_and_layout_mermaid(cyclic).expect("cyclic group references");
    assert_eq!(graph.groups.len(), 3);
    assert_graph_invariants(&graph);
    assert_groups_enclose_exactly_their_members(&graph);

    // Each group is declared at the top level and listed in the next one.
    let mut chained = String::from("flowchart TD\n");
    for i in 0..100 {
        chained.push_str(&format!("subgraph g{}\n g{i}\n N{i}\nend\n", i + 1));
    }
    let graph = parse_and_layout_mermaid(&chained).expect("chained group references");
    assert_graph_invariants(&graph);
    assert_groups_enclose_exactly_their_members(&graph);
    for group in &graph.groups {
        let mut depth = 1;
        let mut parent = group.parent.as_deref();
        while let Some(id) = parent {
            depth += 1;
            parent = find_group(&graph, id).parent.as_deref();
        }
        assert!(depth <= MAX_MERMAID_NESTING);
    }

    // Groups share the node budget, and over-deep blocks are reported once.
    let mut many = String::from("flowchart TD\n");
    for i in 0..(MAX_MERMAID_NODES * 2) {
        many.push_str(&format!("subgraph s{i}\nend\n"));
    }
    let graph = parse_and_layout_mermaid(&many).expect("many groups");
    assert!(graph.truncated);
    assert_graph_invariants(&graph);

    let deep = format!(
        "flowchart TD\n{}A",
        "subgraph\n".repeat(MAX_MERMAID_NESTING + 1) + &"end\nsubgraph\n".repeat(99)
    );
    let graph = parse_and_layout_mermaid(&deep).expect("deep nesting");
    assert!(graph.truncated);
    assert_eq!(graph.warnings.len(), 1);
}

#[test]
fn mermaid_composite_states_scope_their_start_and_end() {
    let src = r#"
stateDiagram-v2
  [*] --> Idle
  Idle --> Running
  state Running {
    [*] --> Sub
    Sub --> [*]
  }
  Running --> [*]
"#;
    let graph = parse_and_layout_mermaid(src).expect("parse composite state");
    assert_graph_invariants(&graph);
    assert_nodes_non_overlapping(&graph);
    assert_groups_enclose_exactly_their_members(&graph);

    let pairs: Vec<_> = graph
        .edges
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("__start__", "Idle"),
            ("Idle", "Running"),
            ("Running.__start__", "Sub"),
            ("Sub", "Running.__end__"),
            ("Running", "__end__"),
        ]
    );
    assert_eq!(graph.groups.len(), 1);
    assert_eq!(
        find_group(&graph, "Running").members,
        ["Running.__start__", "Sub", "Running.__end__"]
    );
    assert!(graph.nodes.iter().all(|n| n.id != "Running"));
}

#[test]
fn mermaid_state_titles_and_stereotypes() {
    let src = r#"
stateDiagram-v2
  state "Active Session" as Active {
    One --> Two
  }
  state fork_state <<fork>>
  state join_state [[join]]
  state pick <<choice>>
  fork_state --> Active
  Active --> join_state
  join_state --> pick
"#;
    let graph = parse_and_layout_mermaid(src).expect("parse stereotypes");
    assert_eq!(find_group(&graph, "Active").title, "Active Session");
    let shape_and_label = |id: &str| {
        let node = graph.nodes.iter().find(|n| n.id == id).unwrap();
        (node.shape, node.label.as_str())
    };
    assert_eq!(
        shape_and_label("fork_state"),
        (NodeShape::StateFork, "fork_state")
    );
    assert_eq!(
        shape_and_label("join_state"),
        (NodeShape::StateFork, "join_state")
    );
    assert_eq!(shape_and_label("pick"), (NodeShape::Diamond, "pick"));
    assert_eq!(graph.nodes.len(), 5);
    assert_groups_enclose_exactly_their_members(&graph);
}
