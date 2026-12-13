use ember::workflow::def::{NodeConfig, WorkflowEdge, WorkflowGraph, WorkflowNode};
use ember::workflow::validate::{validate, RoleCatalog, ValidationError};

struct TestRoles<'a>(&'a [&'a str]);

impl RoleCatalog for TestRoles<'_> {
    fn contains_role(&self, role: &str) -> bool {
        self.0.contains(&role)
    }
}

fn node(key: &str, kind: &str, config: &str) -> WorkflowNode {
    WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, config).unwrap(),
        break_before: false,
        pos_x: None,
        pos_y: None,
    }
}

fn edge(id: &str, source: &str, port: &str, target: &str) -> WorkflowEdge {
    WorkflowEdge {
        edge_id: id.into(),
        from_node: source.into(),
        from_port: port.into(),
        to_node: target.into(),
        max_traversals: None,
        on_exhausted: None,
    }
}

fn pilot() -> WorkflowGraph {
    WorkflowGraph {
        nodes: vec![
            node("start", "start", "{}"),
            node(
                "build",
                "agent",
                r#"{"role":"engineer","brief_template":"Build {{run.input.task}}"}"#,
            ),
            node(
                "qa",
                "command",
                r#"{"command":"check {{nodes.build.output.path}}"}"#,
            ),
            node("done", "end", r#"{"outcome":"succeeded"}"#),
            node("escalate", "end", r#"{"outcome":"escalated"}"#),
        ],
        edges: vec![
            edge("start-build", "start", "ok", "build"),
            edge("build-qa", "build", "ok", "qa"),
            edge("build-escalate", "build", "default", "escalate"),
            edge("qa-done", "qa", "ok", "done"),
            WorkflowEdge {
                max_traversals: Some(3),
                on_exhausted: Some("escalate".into()),
                ..edge("qa-rework", "qa", "fail", "build")
            },
        ],
    }
}

#[test]
fn bounded_rework_keeps_first_attempt_precedence() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    validate(&graph, &roles).unwrap();
    graph.nodes.reverse();
    graph.edges.reverse();
    validate(&graph, &roles).unwrap();
}

#[test]
fn unguarded_cycle_names_an_edge_deterministically() {
    let mut graph = pilot();
    graph.edges[4].max_traversals = None;
    graph.edges[4].on_exhausted = None;
    let roles = TestRoles(&["engineer"]);
    let error = validate(&graph, &roles).unwrap_err();
    assert!(
        matches!(error, ValidationError::UnguardedCycle { ref edge_id, .. } if edge_id == "build-qa")
    );
    graph.nodes.reverse();
    graph.edges.reverse();
    assert_eq!(validate(&graph, &roles).unwrap_err(), error);
}

#[test]
fn exhaustion_route_cannot_create_an_unbounded_cycle() {
    let mut graph = pilot();
    graph.edges[4].on_exhausted = Some("qa".into());
    assert!(matches!(
        validate(&graph, &TestRoles(&["engineer"])),
        Err(ValidationError::UnguardedCycle { edge_id, exhaustion: true }) if edge_id == "qa-rework"
    ));
}

#[test]
fn malformed_traversal_guards_name_the_edge() {
    let mut graph = pilot();
    graph.edges[4].max_traversals = Some(0);
    let roles = TestRoles(&["engineer"]);
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::InvalidGuard { edge_id }) if edge_id == "qa-rework")
    );
    graph.edges[4].max_traversals = Some(3);
    graph.edges[4].on_exhausted = Some("missing".into());
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::UnknownEndpoint { edge_id, endpoint: "on_exhausted", node_key }) if edge_id == "qa-rework" && node_key == "missing")
    );
}

#[test]
fn missing_role_names_node_and_role() {
    let error = validate(&pilot(), &TestRoles(&[])).unwrap_err();
    assert!(
        matches!(error, ValidationError::MissingRole { node_key, role } if node_key == "build" && role == "engineer")
    );
}

#[test]
fn endpoints_and_terminal_nodes_are_validated() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    graph.edges[1].to_node = "missing".into();
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::UnknownEndpoint { edge_id, endpoint: "to_node", node_key }) if edge_id == "build-qa" && node_key == "missing")
    );
    graph.edges[1].to_node = "qa".into();
    graph.edges.push(edge("leave-end", "done", "ok", "qa"));
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::TerminalEdge { edge_id, node_key }) if edge_id == "leave-end" && node_key == "done")
    );
}

#[test]
fn unreachable_node_is_named() {
    let mut graph = pilot();
    graph
        .nodes
        .push(node("orphan", "end", r#"{"outcome":"failed"}"#));
    assert!(
        matches!(validate(&graph, &TestRoles(&["engineer"])), Err(ValidationError::Unreachable { node_key }) if node_key == "orphan")
    );
}

#[test]
fn port_routes_are_case_sensitive_and_require_coverage() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    graph.edges[1].from_port = "OK".into();
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::InvalidPort { edge_id, node_key, port }) if edge_id == "build-qa" && node_key == "build" && port == "OK")
    );
    graph.edges[1].from_port = "ok".into();
    graph.edges.remove(2);
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::MissingPort { node_key, port }) if node_key == "build" && port == "fail")
    );
    graph.edges.push(edge("other-ok", "build", "ok", "done"));
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::DuplicatePort { edge_id, .. }) if edge_id == "other-ok")
    );
}

#[test]
fn condition_routes_and_join_arity_are_checked() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    graph.nodes[2] = node(
        "qa",
        "condition",
        r#"{"expression":{"op":"exists","left":"{{nodes.build.output.path}}"}}"#,
    );
    graph.edges[3].from_port = "true".into();
    graph.edges[4].from_port = "false".into();
    validate(&graph, &roles).unwrap();

    graph.nodes[2] = node("qa", "join", r#"{"wait_for":{"mode":"all"}}"#);
    graph.edges[3].from_port = "ok".into();
    graph.edges[4].from_port = "fail".into();
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::JoinArity { node_key, required: 2, found: 1 }) if node_key == "qa")
    );
}

#[test]
fn template_refs_reject_missing_self_downstream_and_invalid_syntax() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    for target in ["build", "qa", "missing"] {
        let json = format!(
            r#"{{"role":"engineer","brief_template":"{{{{nodes.{target}.output.path}}}}"}}"#
        );
        graph.nodes[1] = node("build", "agent", &json);
        assert!(matches!(
            validate(&graph, &roles),
            Err(ValidationError::TemplateUpstream { node_key, ref_node, field: "brief_template" })
                if node_key == "build" && ref_node == target
        ));
    }
    graph.nodes[1] = node(
        "build",
        "agent",
        r#"{"role":"engineer","brief_template":"{{run.secret.private"}"#,
    );
    let error = validate(&graph, &roles).unwrap_err();
    assert!(
        matches!(error, ValidationError::MalformedTemplate { node_key, field: "brief_template" } if node_key == "build")
    );
}

#[test]
fn start_and_terminal_requirements_are_explicit() {
    let roles = TestRoles(&["engineer"]);
    let mut graph = pilot();
    graph.nodes.push(node("another-start", "start", "{}"));
    assert!(
        matches!(validate(&graph, &roles), Err(ValidationError::StartCount { nodes }) if nodes == ["another-start", "start"])
    );
    graph.nodes.pop();
    graph
        .nodes
        .retain(|node| node.node_key != "done" && node.node_key != "escalate");
    assert_eq!(validate(&graph, &roles), Err(ValidationError::NoEnd));
}

#[test]
fn split_fans_out_and_join_quorum_uses_ordinary_inbound_edges() {
    let mut graph = WorkflowGraph {
        nodes: vec![
            node("start", "start", "{}"),
            node("split", "split", "{}"),
            node("left", "notify", r#"{"message":"left"}"#),
            node("right", "notify", r#"{"message":"right"}"#),
            node("join", "join", r#"{"wait_for":{"mode":"n","count":2}}"#),
            node("done", "end", r#"{"outcome":"succeeded"}"#),
        ],
        edges: vec![
            edge("start-split", "start", "ok", "split"),
            edge("split-left", "split", "branch", "left"),
            edge("split-right", "split", "branch", "right"),
            edge("left-join", "left", "ok", "join"),
            edge("right-join", "right", "ok", "join"),
            edge("join-done", "join", "default", "done"),
        ],
    };
    validate(&graph, &TestRoles(&[])).unwrap();
    graph.nodes[4] = node("join", "join", r#"{"wait_for":{"mode":"n","count":3}}"#);
    assert!(matches!(
        validate(&graph, &TestRoles(&[])),
        Err(ValidationError::JoinArity { node_key, required: 3, found: 2 }) if node_key == "join"
    ));
}

#[test]
fn deeply_nested_control_flow_uses_iterative_graph_walks() {
    let mut graph = WorkflowGraph {
        nodes: vec![node("start", "start", "{}")],
        edges: Vec::new(),
    };
    let mut previous = "start".to_owned();
    for index in 0..5000 {
        let next = format!("work-{index}");
        graph
            .nodes
            .push(node(&next, "notify", r#"{"message":"Working"}"#));
        graph.edges.push(edge(&next, &previous, "ok", &next));
        previous = next;
    }
    graph
        .nodes
        .push(node("done", "end", r#"{"outcome":"succeeded"}"#));
    graph.edges.push(edge("finish", &previous, "ok", "done"));
    validate(&graph, &TestRoles(&[])).unwrap();
}

#[test]
fn shadowed_fallback_cannot_make_an_orphan_reachable() {
    let mut graph = pilot();
    graph
        .nodes
        .push(node("orphan", "end", r#"{"outcome":"failed"}"#));
    graph
        .edges
        .push(edge("start-shadow", "start", "default", "orphan"));
    let roles = TestRoles(&["engineer"]);
    let error = validate(&graph, &roles).expect_err("all start outcomes are routed explicitly");
    assert!(error.to_string().contains("start-shadow"));
    graph.edges.reverse();
    assert_eq!(validate(&graph, &roles).unwrap_err(), error);
}

#[test]
fn fallback_routes_are_live_only_while_an_outcome_has_no_explicit_edge() {
    let mut graph = pilot();
    let roles = TestRoles(&["engineer"]);
    validate(&graph, &roles).unwrap();
    graph
        .edges
        .push(edge("build-fail", "build", "fail", "escalate"));
    let error = validate(&graph, &roles).expect_err("agent now routes both outcomes explicitly");
    assert!(error.to_string().contains("build-escalate"));
}

#[test]
fn join_does_not_count_mutually_exclusive_routes_from_one_source_twice() {
    let graph = WorkflowGraph {
        nodes: vec![
            node("start", "start", "{}"),
            node("check", "command", r#"{"command":"check"}"#),
            node("join", "join", r#"{"wait_for":{"mode":"all"}}"#),
            node("done", "end", r#"{"outcome":"succeeded"}"#),
        ],
        edges: vec![
            edge("start-check", "start", "ok", "check"),
            edge("check-ok", "check", "ok", "join"),
            edge("check-fail", "check", "fail", "join"),
            edge("join-done", "join", "default", "done"),
        ],
    };
    assert!(matches!(
        validate(&graph, &TestRoles(&[])),
        Err(ValidationError::JoinArity { node_key, required: 2, found: 1 }) if node_key == "join"
    ));
}

#[test]
fn exhaustion_handler_can_reference_output_from_its_source() {
    let mut graph = pilot();
    graph.nodes.push(node(
        "report",
        "notify",
        r#"{"message":"Last check: {{nodes.qa.output.summary}}"}"#,
    ));
    graph.edges[4].on_exhausted = Some("report".into());
    graph
        .edges
        .push(edge("report-escalate", "report", "ok", "escalate"));
    validate(&graph, &TestRoles(&["engineer"])).unwrap();
}

#[test]
fn direct_split_edges_to_the_same_join_count_as_distinct_branches() {
    let graph = WorkflowGraph {
        nodes: vec![
            node("start", "start", "{}"),
            node("split", "split", "{}"),
            node("join", "join", r#"{"wait_for":{"mode":"all"}}"#),
            node("done", "end", r#"{"outcome":"succeeded"}"#),
        ],
        edges: vec![
            edge("start-split", "start", "ok", "split"),
            edge("split-left", "split", "branch", "join"),
            edge("split-right", "split", "branch", "join"),
            edge("join-done", "join", "default", "done"),
        ],
    };
    validate(&graph, &TestRoles(&[])).unwrap();
}
