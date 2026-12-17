use ember::workflow::canonical::{canonical_checksum, canonical_json, CanonicalError};
use ember::workflow::def::{
    AgentConfig, EmptyConfig, NodeConfig, VersionStatus, WorkflowDefinition, WorkflowEdge,
    WorkflowGraph, WorkflowNode, WorkflowVersion,
};
use serde_json::json;

fn fixture() -> (WorkflowDefinition, WorkflowVersion, WorkflowGraph) {
    let definition = WorkflowDefinition {
        def_id: "feature-dev".into(),
        name: "Feature Δ".into(),
        description: "Two nodes".into(),
        created_at: 1,
    };
    let version = WorkflowVersion {
        def_id: definition.def_id.clone(),
        version: 3,
        status: VersionStatus::Draft,
        input_schema: Some(json!({"type": "object", "properties": {"z": {}, "a": {}}})),
        settings: json!({"z": 2, "nested": [{"z": 1, "a": 2}, 0]}),
        created_at: 2,
        published_at: None,
        checksum: None,
    };
    let entry = WorkflowNode {
        node_key: "entry".into(),
        label: "Begin".into(),
        config: NodeConfig::Start(EmptyConfig { snapshot: None }),
        break_before: false,
        pos_x: None,
        pos_y: None,
    };
    let worker = WorkflowNode {
        node_key: "worker".into(),
        label: "Build".into(),
        config: NodeConfig::Agent(AgentConfig {
            snapshot: None,
            role: "engineer".into(),
            brief_template: Some("Build\ncarefully".into()),
            output_schema: Some(json!({"z": true, "a": false})),
            timeout_secs: None,
            ports: vec!["retry".into(), "done".into()],
        }),
        break_before: true,
        pos_x: Some(-1.5),
        pos_y: None,
    };
    let begin = WorkflowEdge {
        edge_id: "begin".into(),
        from_node: "entry".into(),
        from_port: "ok".into(),
        to_node: "worker".into(),
        max_traversals: None,
        on_exhausted: None,
    };
    let retry = WorkflowEdge {
        edge_id: "retry".into(),
        from_node: "worker".into(),
        from_port: "retry".into(),
        to_node: "worker".into(),
        max_traversals: Some(3),
        on_exhausted: Some("entry".into()),
    };
    (
        definition,
        version,
        WorkflowGraph {
            nodes: vec![worker, entry],
            edges: vec![retry, begin],
        },
    )
}

#[test]
fn exact_canonical_bytes_and_sha256() {
    let (definition, version, graph) = fixture();
    let expected = concat!(
        r#"{"def_id":"feature-dev","description":"Two nodes","edges":["#,
        r#"{"edge_id":"begin","from_node":"entry","from_port":"ok","max_traversals":null,"on_exhausted":null,"to_node":"worker"},"#,
        r#"{"edge_id":"retry","from_node":"worker","from_port":"retry","max_traversals":3,"on_exhausted":"entry","to_node":"worker"}],"#,
        r#""input_schema":{"properties":{"a":{},"z":{}},"type":"object"},"name":"Feature Δ","nodes":["#,
        r#"{"break_before":false,"config":{},"kind":"start","label":"Begin","node_key":"entry","pos_x":null,"pos_y":null},"#,
        r#"{"break_before":true,"config":{"brief_template":"Build\ncarefully","output_schema":{"a":false,"z":true},"ports":["retry","done"],"role":"engineer"},"kind":"agent","label":"Build","node_key":"worker","pos_x":-1.5,"pos_y":null}],"#,
        r#""settings":{"nested":[{"a":2,"z":1},0],"z":2},"version":3}"#,
        "\n",
    );
    assert_eq!(
        canonical_json(&definition, &version, &graph).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(
        canonical_checksum(&definition, &version, &graph).unwrap(),
        "6ca4c93fa8377a6552bfdf553012b366600fde6635ce28d5c73ea81ed6eb5c83"
    );
}

#[test]
fn canonical_order_and_metadata_are_stable() {
    let (mut definition, mut version, mut graph) = fixture();
    let expected = canonical_json(&definition, &version, &graph).unwrap();
    definition.created_at = 80;
    version.created_at = 90;
    version.published_at = Some(100);
    version.status = VersionStatus::Archived;
    version.checksum = Some("obsolete".into());
    version.settings = serde_json::from_str(r#"{"nested":[{"a":2,"z":1},0],"z":2}"#).unwrap();
    graph.nodes.reverse();
    graph.edges.reverse();
    assert_eq!(
        canonical_json(&definition, &version, &graph).unwrap(),
        expected
    );
}

#[test]
fn checksum_changes_for_identity_graph_and_array_order() {
    let (definition, version, graph) = fixture();
    let expected = canonical_checksum(&definition, &version, &graph).unwrap();
    let mut changed_definition = definition.clone();
    changed_definition.name.push('!');
    assert_ne!(
        canonical_checksum(&changed_definition, &version, &graph).unwrap(),
        expected
    );

    let mut changed_version = version.clone();
    changed_version.version += 1;
    assert_ne!(
        canonical_checksum(&definition, &changed_version, &graph).unwrap(),
        expected
    );

    let mut changed_graph = graph.clone();
    changed_graph.nodes[0].pos_y = Some(2.0);
    assert_ne!(
        canonical_checksum(&definition, &version, &changed_graph).unwrap(),
        expected
    );

    let mut changed_graph = graph.clone();
    changed_graph.edges[0].max_traversals = Some(2);
    assert_ne!(
        canonical_checksum(&definition, &version, &changed_graph).unwrap(),
        expected
    );

    let mut changed_graph = graph.clone();
    let NodeConfig::Agent(config) = &mut changed_graph.nodes[0].config else {
        panic!("fixture must start with its agent node");
    };
    config.ports.reverse();
    assert_ne!(
        canonical_checksum(&definition, &version, &changed_graph).unwrap(),
        expected
    );
}

#[test]
fn invalid_identity_duplicates_and_coordinates_are_rejected() {
    let (definition, mut version, graph) = fixture();
    version.def_id = "other".into();
    assert!(matches!(
        canonical_json(&definition, &version, &graph),
        Err(CanonicalError::DefinitionMismatch { .. })
    ));

    version.def_id.clone_from(&definition.def_id);
    let mut invalid_graph = graph.clone();
    invalid_graph.nodes.push(graph.nodes[0].clone());
    assert!(
        matches!(canonical_json(&definition, &version, &invalid_graph), Err(CanonicalError::DuplicateNode { node_key }) if node_key == "worker")
    );

    let mut invalid_graph = graph.clone();
    invalid_graph.edges.push(graph.edges[0].clone());
    assert!(
        matches!(canonical_json(&definition, &version, &invalid_graph), Err(CanonicalError::DuplicateEdge { edge_id }) if edge_id == "retry")
    );

    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut invalid_graph = graph.clone();
        invalid_graph.nodes[0].pos_y = Some(invalid);
        assert!(
            matches!(canonical_json(&definition, &version, &invalid_graph), Err(CanonicalError::NonFinitePosition { node_key, axis: "pos_y" }) if node_key == "worker")
        );
    }
}

#[test]
fn absent_input_schema_differs_from_explicit_null() {
    let (definition, mut version, graph) = fixture();
    version.input_schema = None;
    let absent = canonical_json(&definition, &version, &graph).unwrap();
    assert!(serde_json::from_slice::<serde_json::Value>(&absent)
        .unwrap()
        .get("input_schema")
        .is_none());
    version.input_schema = Some(serde_json::Value::Null);
    let explicit = canonical_json(&definition, &version, &graph).unwrap();
    assert!(serde_json::from_slice::<serde_json::Value>(&explicit)
        .unwrap()
        .get("input_schema")
        .is_some_and(serde_json::Value::is_null));
}

#[test]
fn precise_workflow_floats_round_trip_through_stored_version_and_node_content() {
    use ember::store::{WorkflowDefVersionRecord, WorkflowNodeRecord};

    let precise = "-3.597847523160892e-242";
    let integers = "[-9223372036854775808,18446744073709551615]";
    let json = format!(r#"{{"nested":[{{"ints":{integers},"value":{precise}}}]}}"#);
    let (definition, _, mut graph) = fixture();
    let version = WorkflowVersion::try_from(WorkflowDefVersionRecord {
        def_id: definition.def_id.clone(),
        version: 4,
        status: "draft".into(),
        input_schema_json: Some(json.clone()),
        settings_json: json.clone(),
        created_at: 1,
        published_at: None,
        checksum: None,
    })
    .unwrap();
    let node = |config_json| {
        WorkflowNode::try_from(WorkflowNodeRecord {
            def_id: definition.def_id.clone(),
            version: version.version,
            node_key: "guard".into(),
            kind: "condition".into(),
            label: String::new(),
            config_json,
            break_before: false,
            pos_x: None,
            pos_y: None,
        })
        .unwrap()
    };
    graph.nodes.push(node(format!(
        r#"{{"expression":{{"op":"==","left":"{{{{run.input.value}}}}","right":{json}}}}}"#
    )));
    let before = canonical_json(&definition, &version, &graph).unwrap();
    let text = std::str::from_utf8(&before).unwrap();
    assert_eq!(text.matches(precise).count(), 3);
    assert_eq!(text.matches(integers).count(), 3);

    let serialized = serde_json::to_value(&graph.nodes[2].config).unwrap();
    graph.nodes[2] = node(serialized["config"].to_string());
    assert_eq!(
        canonical_json(&definition, &version, &graph).unwrap(),
        before
    );
}

#[test]
fn editor_coordinate_zero_is_stable_across_a_sqlite_real_round_trip() {
    let (definition, version, mut graph) = fixture();
    graph.nodes[0].pos_x = Some(-0.0);
    let before = canonical_json(&definition, &version, &graph).unwrap();

    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute("CREATE TABLE editor (pos_x REAL)", []).unwrap();
    db.execute("INSERT INTO editor VALUES (?1)", [-0.0_f64])
        .unwrap();
    let stored: f64 = db
        .query_row("SELECT pos_x FROM editor", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored.to_bits(), 0.0_f64.to_bits());
    graph.nodes[0].pos_x = Some(stored);

    assert_eq!(
        canonical_json(&definition, &version, &graph).unwrap(),
        before
    );
}

#[test]
fn definition_numeric_decoder_keeps_strings_and_escapes_intact() {
    let config = NodeConfig::parse(
        "engineer",
        "agent",
        r#"{"role":"équipe 01e9","brief_template":"literal \"1.2\" and \\ -3","timeout_secs":60}"#,
    )
    .unwrap();
    let NodeConfig::Agent(config) = config else {
        panic!("expected agent config");
    };
    assert_eq!(config.role, "équipe 01e9");
    assert_eq!(
        config.brief_template.as_deref(),
        Some(r#"literal "1.2" and \ -3"#)
    );
    assert_eq!(config.timeout_secs.unwrap().get(), 60);
}

#[test]
fn definition_numeric_decoder_rejects_malformed_and_ambiguous_values() {
    for config in [
        r#"{"role":"engineer","timeout_secs":01}"#,
        r#"{"role":"engineer","timeout_secs":1.}"#,
        r#"{"role":"engineer","timeout_secs":1e-}"#,
        r#"{"role":"engineer","timeout_secs":1-2}"#,
        r#"{"role":"engineer","timeout_secs":1.0}"#,
        r#"{"role":"engineer","timeout_secs":-1}"#,
        r#"{"role":"engineer","output_schema":{"minimum":1e999}}"#,
        r#"{"role":"engineer","r\u006fle":"reviewer"}"#,
    ] {
        assert!(
            NodeConfig::parse("engineer", "agent", config).is_err(),
            "{config}"
        );
    }
    let excessive_nesting = format!(
        r#"{{"role":"engineer","output_schema":{}0{}}}"#,
        "[".repeat(130),
        "]".repeat(130)
    );
    assert!(NodeConfig::parse("engineer", "agent", &excessive_nesting).is_err());
}
