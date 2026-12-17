use ember::store::{WorkflowEdgeRecord, WorkflowNodeRecord};
use ember::workflow::def::{
    JoinConfig, JoinPolicy, NodeConfig, NodeKind, WorkflowEdge, WorkflowNode,
};

fn node(kind: &str, config_json: &str) -> WorkflowNodeRecord {
    WorkflowNodeRecord {
        def_id: "feature-dev".into(),
        version: 3,
        node_key: "example".into(),
        kind: kind.into(),
        label: "Example node".into(),
        config_json: config_json.into(),
        break_before: true,
        pos_x: Some(-1.5),
        pos_y: Some(5.0),
    }
}

#[test]
fn all_v1_kinds_accept_their_configuration() {
    let cases = [
        ("start", r#"{}"#, NodeKind::Start),
        ("agent", r#"{"role":"architect"}"#, NodeKind::Agent),
        ("command", r#"{"command":"cargo test"}"#, NodeKind::Command),
        ("gate", r#"{"prompt":"Approve plan?"}"#, NodeKind::Gate),
        (
            "condition",
            r#"{"expression":{"op":"exists","left":"{{run.input.path}}"}}"#,
            NodeKind::Condition,
        ),
        ("split", r#"{}"#, NodeKind::Split),
        (
            "foreach",
            r#"{"items":"{{nodes.plan.output.tasks}}"}"#,
            NodeKind::Foreach,
        ),
        (
            "join",
            r#"{"wait_for":{"mode":"n","count":2}}"#,
            NodeKind::Join,
        ),
        ("notify", r#"{"message":"Done"}"#, NodeKind::Notify),
        ("end", r#"{"outcome":"succeeded"}"#, NodeKind::End),
    ];
    for (name, json, kind) in cases {
        let parsed = WorkflowNode::try_from(node(name, json)).unwrap();
        assert_eq!(parsed.config.kind(), kind);
        assert_eq!(kind.as_str(), name);
        assert_eq!(parsed.node_key, "example");
        assert_eq!(parsed.label, "Example node");
        assert!(parsed.break_before);
        assert_eq!((parsed.pos_x, parsed.pos_y), (Some(-1.5), Some(5.0)));
    }
}

#[test]
fn invalid_node_config_names_node_without_echoing_values() {
    for config in [
        r#"{"role":true}"#,
        r#"{"role":"architect","alien":"private-value"}"#,
        r#"{"role":"architect","role":"reviewer"}"#,
        r#"["private-value"]"#,
        r#"{}"#,
        r#"{"role":"   "}"#,
    ] {
        let error = WorkflowNode::try_from(node("agent", config))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("example") && error.contains("agent"),
            "{error}"
        );
        assert!(!error.contains("private-value"), "{error}");
    }
}

#[test]
fn unknown_kind_names_node() {
    let error = WorkflowNode::try_from(node("unsupported", "{}"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("example") && error.contains("unsupported"),
        "{error}"
    );
}

#[test]
fn stored_edge_keeps_traversal_metadata() {
    let edge = WorkflowEdge::from(WorkflowEdgeRecord {
        def_id: "feature-dev".into(),
        version: 3,
        edge_id: "retry".into(),
        from_node: "qa".into(),
        from_port: "fail".into(),
        to_node: "engineer".into(),
        max_traversals: Some(3),
        on_exhausted: Some("escalate".into()),
    });
    assert_eq!(edge.edge_id, "retry");
    assert_eq!(edge.from_node, "qa");
    assert_eq!(edge.from_port, "fail");
    assert_eq!(edge.to_node, "engineer");
    assert_eq!(edge.max_traversals, Some(3));
    assert_eq!(edge.on_exhausted.as_deref(), Some("escalate"));
}

#[test]
fn stored_versions_keep_lifecycle_and_json_metadata() {
    use ember::store::WorkflowDefVersionRecord;
    use ember::workflow::def::{VersionStatus, WorkflowVersion};
    use serde_json::json;

    for (name, status) in [
        ("draft", VersionStatus::Draft),
        ("published", VersionStatus::Published),
        ("archived", VersionStatus::Archived),
    ] {
        let version = WorkflowVersion::try_from(WorkflowDefVersionRecord {
            def_id: "feature-dev".into(),
            version: 3,
            status: name.into(),
            input_schema_json: Some(r#"{"type":"object"}"#.into()),
            settings_json: r#"{"mode":"step"}"#.into(),
            created_at: 100,
            published_at: Some(101),
            checksum: Some("digest".into()),
        })
        .unwrap();
        assert_eq!(version.def_id, "feature-dev");
        assert_eq!(version.version, 3);
        assert_eq!(version.status, status);
        assert_eq!(version.input_schema, Some(json!({"type": "object"})));
        assert_eq!(version.settings, json!({"mode": "step"}));
        assert_eq!(version.created_at, 100);
        assert_eq!(version.published_at, Some(101));
        assert_eq!(version.checksum.as_deref(), Some("digest"));
    }
}

#[test]
fn edge_without_from_port_defaults_to_ok() {
    let edge: WorkflowEdge =
        serde_json::from_str(r#"{"edge_id":"begin","from_node":"start","to_node":"build"}"#)
            .unwrap();
    assert_eq!(edge.from_port, "ok");
    assert_eq!(edge.max_traversals, None);
    assert_eq!(edge.on_exhausted, None);
}

#[test]
fn agent_config_preserves_brief_output_schema_timeout_and_ports() {
    let config = NodeConfig::parse(
        "engineer",
        "agent",
        r#"{"role":"engineer","brief_template":"Build {{run.input.task}}","output_schema":{"type":"object"},"timeout_secs":60,"ports":["blocked"]}"#,
    )
    .unwrap();
    let NodeConfig::Agent(config) = config else {
        panic!("expected agent config");
    };
    assert_eq!(config.role, "engineer");
    assert_eq!(
        config.brief_template.as_deref(),
        Some("Build {{run.input.task}}")
    );
    assert_eq!(
        config.output_schema,
        Some(serde_json::json!({"type":"object"}))
    );
    assert_eq!(config.timeout_secs.map(std::num::NonZeroU64::get), Some(60));
    assert_eq!(config.ports, ["blocked"]);
}

#[test]
fn nested_configuration_requires_objects_and_rejects_unknown_fields() {
    for (kind, config) in [
        ("join", r#"{"wait_for":{"mode":"all","count":2}}"#),
        ("join", r#"{"wait_for":{"mode":"any","unexpected":true}}"#),
        ("join", r#"{"wait_for":["all"]}"#),
        (
            "condition",
            r#"{"expression":["exists","{{run.input.path}}"]}"#,
        ),
    ] {
        let error = NodeConfig::parse("example", kind, config)
            .expect_err("nested configuration must be a strict JSON object")
            .to_string();
        assert!(error.contains("example") && error.contains(kind), "{error}");
    }
}

#[test]
fn join_all_and_any_accept_only_the_mode() {
    for (json, policy) in [
        (r#"{"wait_for":{"mode":"all"}}"#, JoinPolicy::All {}),
        (r#"{"wait_for":{"mode":"any"}}"#, JoinPolicy::Any {}),
    ] {
        let config = NodeConfig::parse("join", "join", json).unwrap();
        assert_eq!(
            config,
            NodeConfig::Join(JoinConfig {
                snapshot: None,
                wait_for: policy
            })
        );
    }
}
