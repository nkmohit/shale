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
