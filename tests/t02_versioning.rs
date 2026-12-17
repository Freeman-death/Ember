use ember::store::workflow_defs::WorkflowLifecycleError;
use ember::store::Db;
use ember::workflow::canonical::canonical_checksum;
use ember::workflow::def::{
    NodeConfig, VersionStatus, WorkflowDraft, WorkflowEdge, WorkflowGraph, WorkflowNode,
};
use ember::workflow::validate::ValidationError;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};

fn node(key: &str, kind: &str, config: &str) -> WorkflowNode {
    WorkflowNode {
        node_key: key.into(),
        label: key.into(),
        config: NodeConfig::parse(key, kind, config).unwrap(),
        break_before: true,
        pos_x: Some(13.25),
        pos_y: Some(-0.0),
    }
}

fn edge(key: &str, from_node: &str, from_port: &str, to_node: &str) -> WorkflowEdge {
    WorkflowEdge {
        edge_id: key.into(),
        from_node: from_node.into(),
        from_port: from_port.into(),
        to_node: to_node.into(),
        max_traversals: None,
        on_exhausted: None,
    }
}

fn content() -> WorkflowDraft {
    WorkflowDraft {
        input_schema: Some(json!({"type":"object"})),
        settings: json!({"mode":"step", "guards":[1, 2]}),
        graph: WorkflowGraph {
            nodes: vec![
                node("start", "start", "{}"),
                node(
                    "build",
                    "agent",
                    r#"{"role":"engineer","brief_template":"Build {{run.input.task}}"}"#,
                ),
                node("finish", "end", r#"{"outcome":"succeeded"}"#),
            ],
            edges: vec![
                edge("begin", "start", "ok", "build"),
                edge("finish", "build", "default", "finish"),
            ],
        },
    }
}

fn roles() -> BTreeSet<String> {
    BTreeSet::from(["engineer".into()])
}

#[test]
fn published_edit_creates_next_draft_without_changing_source() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("workflow.sqlite")).unwrap();
    let mut draft = content();
    let v1 = db
        .create_workflow_definition("feature", "Feature", "Development workflow", &draft)
        .unwrap();
    assert_eq!(v1.status, VersionStatus::Draft);
    assert_eq!(v1.version, 1);
    assert_eq!(v1.checksum, None);
    assert_eq!(v1.published_at, None);

    let edited = db.edit_workflow_definition("feature", 1, &draft).unwrap();
    assert_eq!(edited, v1);

    let published = db
        .publish_workflow_definition("feature", 1, &roles())
        .unwrap();
    assert_eq!(published.status, VersionStatus::Published);
    assert!(published.published_at.is_some());
    let definition = db.get_workflow_def("feature").unwrap().unwrap();
    assert_eq!(
        published.checksum.as_deref(),
        Some(
            canonical_checksum(&definition.clone().into(), &published, &draft.graph)
                .unwrap()
                .as_str()
        )
    );
    let version_snapshot = db.get_workflow_def_version("feature", 1).unwrap().unwrap();
    let nodes_snapshot = db.list_workflow_nodes("feature", 1).unwrap();
    let edges_snapshot = db.list_workflow_edges("feature", 1).unwrap();

    draft.graph.nodes[1] = node(
        "build",
        "agent",
        r#"{"role":"engineer","timeout_secs":120}"#,
    );
    draft.graph.nodes[1].pos_x = Some(71.5);
    draft.graph.nodes[1].break_before = false;
    draft.graph.nodes[1].label = "Revised Build".into();
    draft.graph.edges[1].max_traversals = Some(2);
    draft.graph.edges[1].on_exhausted = Some("finish".into());
    draft.settings = json!({"mode":"auto"});
    draft.input_schema = Some(json!(null));

    let derived = db.edit_workflow_definition("feature", 1, &draft).unwrap();
    assert_eq!(derived.version, 2);
    assert_eq!(derived.status, VersionStatus::Draft);
    assert_eq!(derived.checksum, None);
    assert_eq!(derived.published_at, None);
    assert_eq!(derived.settings, draft.settings);
    assert_eq!(derived.input_schema, draft.input_schema);
    let edited = db.list_workflow_nodes("feature", 2).unwrap();
    assert_eq!(edited[0].label, "Revised Build");
    assert_eq!(edited[0].pos_x, Some(71.5));
    assert!(!edited[0].break_before);
    assert!(edited[0].config_json.contains("timeout_secs"));

    assert_eq!(db.get_workflow_def("feature").unwrap().unwrap(), definition);
    assert_eq!(
        db.get_workflow_def_version("feature", 1).unwrap().unwrap(),
        version_snapshot
    );
    assert_eq!(
        db.list_workflow_nodes("feature", 1).unwrap(),
        nodes_snapshot
    );
    assert_eq!(
        db.list_workflow_edges("feature", 1).unwrap(),
        edges_snapshot
    );
}

#[test]
fn publish_uses_stored_graph_and_keeps_invalid_versions_draft() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workflow.sqlite");
    let db = Db::open(&path).unwrap();
    let mut draft = content();
    draft
        .graph
        .nodes
        .push(node("orphan", "end", r#"{"outcome":"failed"}"#));
    db.create_workflow_definition("feature", "Feature", "", &draft)
        .unwrap();
    let snapshot = db.get_workflow_def_version("feature", 1).unwrap().unwrap();

    assert!(matches!(
        db.publish_workflow_definition("feature", 1, &roles()),
        Err(WorkflowLifecycleError::Validation(ValidationError::Unreachable { node_key })) if node_key == "orphan"
    ));
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.get_workflow_def_version("feature", 1).unwrap().unwrap(),
        snapshot
    );

    db.edit_workflow_definition("feature", 1, &content())
        .unwrap();
    assert!(matches!(
        db.publish_workflow_definition("feature", 1, &BTreeSet::new()),
        Err(WorkflowLifecycleError::Validation(ValidationError::MissingRole { node_key, role })) if node_key == "build" && role == "engineer"
    ));
    let still_draft = db.get_workflow_def_version("feature", 1).unwrap().unwrap();
    assert_eq!(still_draft.status, "draft");
    assert_eq!(still_draft.checksum, None);
    assert_eq!(still_draft.published_at, None);
    db.publish_workflow_definition("feature", 1, &roles())
        .unwrap();
}

#[test]
fn draft_graph_write_failure_rolls_back_create_replace_and_derivation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workflow.sqlite");
    let db = Db::open(&path).unwrap();
    let draft = content();
    let mut invalid = draft.clone();
    invalid.settings = json!({"mode":"changed"});
    invalid.graph.nodes[1].label = "Uncommitted change".into();
    invalid.graph.edges[1].to_node = "missing".into();

    assert!(db
        .create_workflow_definition("broken", "Broken", "", &invalid)
        .is_err());
    assert!(db.get_workflow_def("broken").unwrap().is_none());
    assert!(db.get_workflow_def_version("broken", 1).unwrap().is_none());

    db.create_workflow_definition("feature", "Feature", "", &draft)
        .unwrap();
    let snapshot = db.get_workflow_def_version("feature", 1).unwrap().unwrap();
    let nodes = db.list_workflow_nodes("feature", 1).unwrap();
    let edges = db.list_workflow_edges("feature", 1).unwrap();
    assert!(db.edit_workflow_definition("feature", 1, &invalid).is_err());
    drop(db);

    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.get_workflow_def_version("feature", 1).unwrap().unwrap(),
        snapshot
    );
    assert_eq!(db.list_workflow_nodes("feature", 1).unwrap(), nodes);
    assert_eq!(db.list_workflow_edges("feature", 1).unwrap(), edges);

    db.publish_workflow_definition("feature", 1, &roles())
        .unwrap();
    assert!(db.edit_workflow_definition("feature", 1, &invalid).is_err());
    assert!(db.get_workflow_def_version("feature", 2).unwrap().is_none());
    assert!(db.list_workflow_nodes("feature", 2).unwrap().is_empty());
    assert!(db.list_workflow_edges("feature", 2).unwrap().is_empty());
    assert_eq!(
        db.edit_workflow_definition("feature", 1, &draft)
            .unwrap()
            .version,
        2
    );
}

#[test]
fn archive_preserves_checksum_and_published_at_and_refuses_wrong_states() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("workflow.sqlite")).unwrap();
    db.create_workflow_definition("feature", "Feature", "", &content())
        .unwrap();
    assert!(matches!(
        db.archive_workflow_definition("feature", 1),
        Err(WorkflowLifecycleError::WrongStatus {
            found: VersionStatus::Draft,
            ..
        })
    ));
    let mut published = db
        .publish_workflow_definition("feature", 1, &roles())
        .unwrap();
    assert!(matches!(
        db.publish_workflow_definition("feature", 1, &roles()),
        Err(WorkflowLifecycleError::WrongStatus {
            found: VersionStatus::Published,
            ..
        })
    ));
    let nodes = db.list_workflow_nodes("feature", 1).unwrap();
    let edges = db.list_workflow_edges("feature", 1).unwrap();
    let archived = db.archive_workflow_definition("feature", 1).unwrap();
    published.status = VersionStatus::Archived;
    assert_eq!(archived, published);
    assert_eq!(db.list_workflow_nodes("feature", 1).unwrap(), nodes);
    assert_eq!(db.list_workflow_edges("feature", 1).unwrap(), edges);
    assert!(matches!(
        db.edit_workflow_definition("feature", 1, &content()),
        Err(WorkflowLifecycleError::WrongStatus {
            found: VersionStatus::Archived,
            ..
        })
    ));
}

#[test]
fn concurrent_edits_allocate_distinct_versions_across_handles() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workflow.sqlite");
    let db = Db::open(&path).unwrap();
    db.create_workflow_definition("feature", "Feature", "", &content())
        .unwrap();
    db.publish_workflow_definition("feature", 1, &roles())
        .unwrap();
    let handles = vec![Db::open(&path).unwrap(), Db::open(&path).unwrap()];
    let barrier = Arc::new(Barrier::new(2));
    let mut threads = Vec::new();
    for (index, handle) in handles.into_iter().enumerate() {
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let mut draft = content();
            draft.graph.nodes[1].label = format!("editor-{index}");
            barrier.wait();
            handle
                .edit_workflow_definition("feature", 1, &draft)
                .unwrap()
                .version
        }));
    }
    let versions = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(versions, BTreeSet::from([2, 3]));
    let labels = (2..=3)
        .map(|version| {
            db.list_workflow_nodes("feature", version).unwrap()[0]
                .label
                .clone()
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        labels,
        BTreeSet::from(["editor-0".into(), "editor-1".into()])
    );
}

#[test]
fn invalid_positions_do_not_silently_become_null_in_sqlite() {
    let temp = tempfile::tempdir().unwrap();
    let db = Db::open(&temp.path().join("workflow.sqlite")).unwrap();
    let mut draft = content();
    draft.graph.nodes[1].pos_y = Some(f64::NAN);
    let error = db
        .create_workflow_definition("feature", "Feature", "", &draft)
        .unwrap_err();
    assert!(error.to_string().contains("build"));
    assert!(error.to_string().contains("pos_y"));
    assert!(db.get_workflow_def("feature").unwrap().is_none());
}

#[test]
fn draft_writes_refuse_configs_that_cannot_be_read_back() {
    use ember::workflow::def::{CommandConfig, DefinitionError};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workflow.sqlite");
    let db = Db::open(&path).unwrap();
    let valid = content();
    db.create_workflow_definition("feature", "Feature", "", &valid)
        .unwrap();
    let before = db.get_workflow_def_version("feature", 1).unwrap().unwrap();
    let nodes = db.list_workflow_nodes("feature", 1).unwrap();
    let edges = db.list_workflow_edges("feature", 1).unwrap();

    let mut blank = valid.clone();
    blank.settings = json!({"mode":"uncommitted"});
    blank.graph.nodes[1].config = NodeConfig::Command(CommandConfig {
        snapshot: None,
        command: " ".into(),
        timeout_secs: None,
        evidence: None,
    });

    let mut too_deep = valid.clone();
    let NodeConfig::Agent(agent) = &mut too_deep.graph.nodes[1].config else {
        panic!("fixture must contain an agent");
    };
    let schema = (0..130).fold(json!("leaf"), |value, _| json!([value]));
    agent.output_schema = Some(schema);

    let mut explicit_null = valid.clone();
    let NodeConfig::Agent(agent) = &mut explicit_null.graph.nodes[1].config else {
        panic!("fixture must contain an agent");
    };
    agent.output_schema = Some(json!(null));

    for invalid in [blank, too_deep, explicit_null] {
        let created = db.create_workflow_definition("broken", "Broken", "", &invalid);
        assert!(matches!(
            created,
            Err(WorkflowLifecycleError::Definition(DefinitionError::InvalidConfig { node_key, .. })) if node_key == "build"
        ));
        assert!(db.get_workflow_def("broken").unwrap().is_none());

        let replaced = db.edit_workflow_definition("feature", 1, &invalid);
        assert!(matches!(
            replaced,
            Err(WorkflowLifecycleError::Definition(DefinitionError::InvalidConfig { node_key, .. })) if node_key == "build"
        ));
    }

    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.get_workflow_def_version("feature", 1).unwrap().unwrap(),
        before
    );
    assert_eq!(db.list_workflow_nodes("feature", 1).unwrap(), nodes);
    assert_eq!(db.list_workflow_edges("feature", 1).unwrap(), edges);
    assert!(db.get_workflow_def_version("broken", 1).unwrap().is_none());
}
