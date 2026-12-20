use ember::store::workflow_defs::WorkflowLifecycleError;
use ember::store::Db;
use ember::workflow::def::VersionStatus;
use ember::workflow::interchange::{
    decode_document, encode_document, WorkflowFormat, MAX_DOCUMENT_BYTES,
};
use std::collections::BTreeSet;

const CANONICAL_JSON: &str = concat!(
    r#"{"def_id":"precise","description":"Exact scalar values","edges":["#,
    r#"{"edge_id":"travel","from_node":"start","from_port":"ok","max_traversals":null,"on_exhausted":null,"to_node":"done"}],"#,
    r#""input_schema":null,"name":"Round trip","nodes":["#,
    r#"{"break_before":false,"config":{"outcome":"succeeded"},"kind":"end","label":"","node_key":"done","pos_x":null,"pos_y":null},"#,
    r#"{"break_before":false,"config":{},"kind":"start","label":"","node_key":"start","pos_x":0.0,"pos_y":null}],"#,
    r#""settings":{"1":["1.0","+2","~","true","yes","line\n\n","⚡"],"floats":[-0.0,5e-324,-3.597847523160892e-242,1.7976931348623157e+308],"int":[-9223372036854775808,18446744073709551615]},"version":2}"#,
    "\n"
);

#[test]
fn canonical_yaml_json_roundtrip_is_byte_stable() {
    let workspace = tempfile::tempdir().unwrap();
    let db1 = Db::open(&workspace.path().join("one.sqlite")).unwrap();
    let baseline_count = db1.list_workflow_def_versions().unwrap().len();
    let doc = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    let draft = db1.import_workflow_definition(&doc).unwrap();
    assert_eq!(draft.version, 2);
    assert_eq!(draft.status, VersionStatus::Draft);
    assert!(db1
        .get_workflow_def_version("precise", 1)
        .unwrap()
        .is_none());
    assert_eq!(
        db1.list_workflow_def_versions().unwrap().len(),
        baseline_count + 1
    );
    let snapshot = db1.load_workflow_definition("precise", 2).unwrap();
    let yaml = encode_document(&snapshot, WorkflowFormat::Yaml).unwrap();
    assert!(yaml.ends_with(b"\n") && !yaml.ends_with(b"\n\n"));
    let json = encode_document(&snapshot, WorkflowFormat::Json).unwrap();
    assert_eq!(json, CANONICAL_JSON.as_bytes());

    let db2 = Db::open(&workspace.path().join("two.sqlite")).unwrap();
    let replay = decode_document(&yaml, WorkflowFormat::Yaml).unwrap();
    db2.import_workflow_definition(&replay).unwrap();
    let snapshot2 = db2.load_workflow_definition("precise", 2).unwrap();
    assert_eq!(
        encode_document(&snapshot2, WorkflowFormat::Yaml).unwrap(),
        yaml
    );
    assert_eq!(
        encode_document(&snapshot2, WorkflowFormat::Json).unwrap(),
        json
    );
}

#[test]
fn imports_are_idempotent_but_cannot_overwrite_published_or_conflicting_data() {
    let workspace = tempfile::tempdir().unwrap();
    let db = Db::open(&workspace.path().join("one.sqlite")).unwrap();
    let baseline_count = db.list_workflow_def_versions().unwrap().len();
    let mut doc = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    let initial = db.import_workflow_definition(&doc).unwrap();
    assert_eq!(db.import_workflow_definition(&doc).unwrap(), initial);
    let published = db
        .publish_workflow_definition("precise", 2, &BTreeSet::new())
        .unwrap();
    assert_eq!(db.import_workflow_definition(&doc).unwrap(), published);
    doc.draft.settings = serde_json::json!({"mode":"changed"});
    assert!(matches!(
        db.import_workflow_definition(&doc),
        Err(WorkflowLifecycleError::ImportConflict { .. })
    ));
    doc.version = 3;
    doc.name.push('!');
    assert!(matches!(
        db.import_workflow_definition(&doc),
        Err(WorkflowLifecycleError::ImportConflict { .. })
    ));
    assert_eq!(
        db.list_workflow_def_versions().unwrap().len(),
        baseline_count + 1
    );
    let snapshot = db.load_workflow_definition("precise", 2).unwrap();
    assert_eq!(snapshot.version, published);
    assert_eq!(
        encode_document(&snapshot, WorkflowFormat::Json).unwrap(),
        CANONICAL_JSON.as_bytes()
    );
}

#[test]
fn omission_and_explicit_null_are_distinct() {
    let absent = CANONICAL_JSON.replace(r#""input_schema":null,"#, "");
    let omitted = decode_document(absent.as_bytes(), WorkflowFormat::Json).unwrap();
    assert_eq!(omitted.draft.input_schema, None);
    let explicit = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    assert_eq!(explicit.draft.input_schema, Some(serde_json::Value::Null));
}

#[test]
fn unsafe_or_ambiguous_documents_are_rejected() {
    let sets = [
        "settings: &a {}\n",
        "settings: *a\n",
        "settings: !local text\n",
        "settings: { n: .nan }\n",
        "settings: { n: 1e999 }\n",
        "settings: { n: 18446744073709551616 }\n",
        "settings: { 1: text }\n",
        "settings: { true: text }\n",
        "settings: { a: 1, a: 2 }\n",
        "settings: {}\n---\nother: {}\n",
    ];
    for invalid in sets {
        let yaml =
            format!("def_id: precise\nname: Test\nversion: 2\nnodes: []\nedges: []\n{invalid}");
        assert!(
            decode_document(yaml.as_bytes(), WorkflowFormat::Yaml).is_err(),
            "{yaml}"
        );
    }
    let duplicate_json = CANONICAL_JSON.replace(
        r#""input_schema":null,"#,
        r#""input_schema":null,"input_schema":false,"#,
    );
    assert!(decode_document(duplicate_json.as_bytes(), WorkflowFormat::Json).is_err());
    assert!(decode_document(&vec![b' '; MAX_DOCUMENT_BYTES + 1], WorkflowFormat::Yaml).is_err());
    assert!(decode_document(&[0xff], WorkflowFormat::Yaml).is_err());
}

#[test]
fn graph_import_failure_rolls_back_the_new_definition() {
    let workspace = tempfile::tempdir().unwrap();
    let db = Db::open(&workspace.path().join("one.sqlite")).unwrap();
    let baseline = db.list_workflow_def_versions().unwrap();
    let mut doc = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    doc.draft.graph.edges[0].to_node = "missing".into();
    assert!(db.import_workflow_definition(&doc).is_err());
    assert!(db.get_workflow_def("precise").unwrap().is_none());
    assert_eq!(db.list_workflow_def_versions().unwrap(), baseline);
}

#[test]
fn canonical_exports_apply_the_same_byte_limit_as_imports() {
    use ember::workflow::interchange::InterchangeError;

    let workspace = tempfile::tempdir().unwrap();
    let db = Db::open(&workspace.path().join("boundary.sqlite")).unwrap();
    let doc = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    db.import_workflow_definition(&doc).unwrap();
    let baseline = db.load_workflow_definition("precise", 2).unwrap();

    for format in [WorkflowFormat::Json, WorkflowFormat::Yaml] {
        let mut snapshot = baseline.clone();
        let baseline_size = encode_document(&snapshot, format).unwrap().len();
        snapshot
            .definition
            .description
            .push_str(&"x".repeat(MAX_DOCUMENT_BYTES - baseline_size));
        let maximum = encode_document(&snapshot, format).unwrap();
        assert_eq!(maximum.len(), MAX_DOCUMENT_BYTES);
        let decoded = decode_document(&maximum, format).unwrap();
        assert_eq!(decoded.description, snapshot.definition.description);

        snapshot.definition.description.push('x');
        assert!(matches!(
            encode_document(&snapshot, format),
            Err(InterchangeError::TooLarge)
        ));
    }
}

#[test]
fn workflow_document_node_and_edge_records_require_maps() {
    for positional in [
        r#"["positional","Positional","",1,null,{},[],[]]"#,
        r#"{"def_id":"positional","name":"Positional","version":1,"nodes":[["start","start","",{},false,null,null]],"edges":[]}"#,
        r#"{"def_id":"positional","name":"Positional","version":1,"nodes":[],"edges":[["route","start","ok","finish",null,null]]}"#,
    ] {
        for format in [WorkflowFormat::Json, WorkflowFormat::Yaml] {
            assert!(
                decode_document(positional.as_bytes(), format).is_err(),
                "{format:?} {positional}"
            );
        }
    }
}

#[test]
fn exports_refuse_documents_with_unimportable_nesting() {
    let workspace = tempfile::tempdir().unwrap();
    let db = Db::open(&workspace.path().join("depth.sqlite")).unwrap();
    let mut doc = decode_document(CANONICAL_JSON.as_bytes(), WorkflowFormat::Json).unwrap();
    doc.draft.settings = (0..127).fold(serde_json::Value::Null, |value, _| {
        serde_json::Value::Array(vec![value])
    });
    db.import_workflow_definition(&doc).unwrap();
    let snapshot = db.load_workflow_definition("precise", 2).unwrap();
    for format in [WorkflowFormat::Json, WorkflowFormat::Yaml] {
        assert!(encode_document(&snapshot, format).is_err(), "{format:?}");
    }
}

#[test]
fn generated_scalar_imports_survive_reopen_and_canonical_reencoding() {
    for name in [
        "true", "1.0", "雪", "a: b", "quote \"", "x\\y", "01", "null",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let input = CANONICAL_JSON.replace("\"Round trip\"", &serde_json::to_string(name).unwrap());
        let db = Db::open(&path).unwrap();
        let doc = decode_document(input.as_bytes(), WorkflowFormat::Json).unwrap();
        db.import_workflow_definition(&doc).unwrap();
        drop(db);
        let reopened = Db::open(&path).unwrap();
        let snapshot = reopened.load_workflow_definition("precise", 2).unwrap();
        assert_eq!(
            encode_document(&snapshot, WorkflowFormat::Json).unwrap(),
            input.as_bytes()
        );
    }
}
