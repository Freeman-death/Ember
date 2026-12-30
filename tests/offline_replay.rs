//! #153. Fixed synthetic seeds + exhaustive 8³ combinations per boundary.
//! No RNG, providers or external network. Run with a 120s replay deadline
//! after compilation: cargo test --locked --offline --test offline_replay.
use ember::approver::{
    bound_args_hash, parse_tty_answer, ApprovalDenial, Approver, Decision, PolicyApprover,
    PROMPT_MAX_CHARS,
};
use ember::daemon::protocol::{
    parse_request, to_line, IncomingError, MAX_REQUEST_BYTES, PROTOCOL_VERSION,
};
use ember::ingress::{
    handle, CallbackStore, HttpRequest, IngressConfig, MAX_BODY_LEN, MAX_KEY_LEN,
};
use ember::store::Db;
use ember::tools::local::Workspace;
use ember::workflow::interchange::{
    decode_document, encode_document, InterchangeError, WorkflowFormat, MAX_DOCUMENT_BYTES,
};

fn triples(atoms: [&str; 8], separator: &str) -> Vec<String> {
    let mut cases = Vec::new();
    for a in atoms {
        for b in atoms {
            for c in atoms {
                cases.push([a, b, c].join(separator));
            }
        }
    }
    cases
}

fn corpus() -> Vec<String> {
    triples(["a", "雪", "💥", "e\u{301}", "\r\n", "\0", "\\", "\""], "")
}

#[test]
fn control_frame_replay() {
    for id in ["a", "雪", "a\\b", "line\nbreak"] {
        let frame =
            serde_json::json!({"v": PROTOCOL_VERSION, "id": id, "cmd":"status"}).to_string();
        for (end, _) in frame.char_indices() {
            assert_eq!(
                parse_request(&frame[..end]).unwrap_err(),
                IncomingError::Malformed
            );
        }
        let request = parse_request(&frame).unwrap();
        assert_eq!(request.id, id);
        let encoded = to_line(&request).unwrap();
        assert_eq!(encoded.lines().count(), 1);
        assert_eq!(to_line(&parse_request(&encoded).unwrap()).unwrap(), encoded);
    }
    for id in corpus() {
        let mut frame = serde_json::json!({"v": PROTOCOL_VERSION, "id": id, "cmd":"events.tail", "follow":true});
        let request = parse_request(&frame.to_string()).unwrap();
        assert_eq!(request.id, id);
        assert_eq!(
            parse_request(to_line(&request).unwrap().trim_end()).unwrap(),
            request
        );
        frame["follow"] = serde_json::Value::String(id);
        assert_eq!(
            parse_request(&frame.to_string()),
            Err(IncomingError::Malformed)
        );
    }
    let mut padded = serde_json::json!({"v":PROTOCOL_VERSION,"id":"雪","cmd":"status"}).to_string();
    padded.push_str(&" ".repeat(MAX_REQUEST_BYTES - padded.len()));
    assert_eq!(parse_request(&padded).unwrap().id, "雪");
    padded.push(' ');
    assert_eq!(parse_request(&padded), Err(IncomingError::TooLarge));
    assert_eq!(
        parse_request(r#"{"v":99,"id":"雪","cmd":"status"}"#),
        Err(IncomingError::VersionMismatch(99))
    );
    assert_eq!(
        parse_request(&"x".repeat(MAX_REQUEST_BYTES + 1)).unwrap_err(),
        IncomingError::TooLarge
    );
}

#[test]
fn workflow_document_replay() {
    let seed = r#"{"def_id":"demo","name":"雪","description":"","nodes":[{"node_key":"start","kind":"start","config":{}},{"node_key":"done","kind":"end","config":{"outcome":"succeeded"}}],"edges":[{"edge_id":"travel","from_node":"start","from_port":"ok","to_node":"done"}],"version":1}"#;
    let large = vec![b'x'; MAX_DOCUMENT_BYTES + 1];
    for format in [WorkflowFormat::Json, WorkflowFormat::Yaml] {
        assert_eq!(decode_document(seed.as_bytes(), format).unwrap().name, "雪");
        for end in 0..seed.len() {
            assert!(
                decode_document(&seed.as_bytes()[..end], format).is_err(),
                "prefix {end}"
            );
        }
        assert!(matches!(
            decode_document(&large, format),
            Err(InterchangeError::TooLarge)
        ));
    }
    let yaml = "def_id: demo\nname: 雪\ndescription: ''
nodes:
  - node_key: start
    kind: start
    config: {}
  - node_key: done
    kind: end
    config: {outcome: succeeded}
edges:
  - edge_id: travel
    from_node: start
    from_port: ok
    to_node: done
version: 1";
    assert!(decode_document(yaml.as_bytes(), WorkflowFormat::Json).is_err());
    for end in 0..yaml.len() {
        assert!(
            decode_document(&yaml.as_bytes()[..end], WorkflowFormat::Yaml).is_err(),
            "YAML prefix {end}"
        );
    }
    let doc = decode_document(yaml.as_bytes(), WorkflowFormat::Yaml).unwrap();
    assert_eq!(
        doc,
        decode_document(seed.as_bytes(), WorkflowFormat::Json).unwrap()
    );
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("replay.sqlite")).unwrap();
    let baseline = db.list_workflow_def_versions().unwrap().len();
    let draft = db.import_workflow_definition(&doc).unwrap();
    let snapshot = db.load_workflow_definition("demo", 1).unwrap();
    for (text, format) in [(seed, WorkflowFormat::Json), (yaml, WorkflowFormat::Yaml)] {
        let encoded = encode_document(&snapshot, format).unwrap();
        let replay = decode_document(&encoded, format).unwrap();
        assert_eq!(db.import_workflow_definition(&replay).unwrap(), draft);
        let mut padded = text.as_bytes().to_vec();
        padded.resize(MAX_DOCUMENT_BYTES, b' ');
        assert_eq!(decode_document(&padded, format).unwrap(), doc);
        padded.push(b' ');
        assert!(matches!(
            decode_document(&padded, format),
            Err(InterchangeError::TooLarge)
        ));
        for name in corpus() {
            let value = serde_json::to_string(&name).unwrap();
            let field = if format == WorkflowFormat::Json {
                "\"雪\""
            } else {
                "雪"
            };
            let invalid = text.replace(field, &format!("[{value}]"));
            assert!(decode_document(invalid.as_bytes(), format).is_err());
        }
    }
    assert_eq!(db.list_workflow_def_versions().unwrap().len(), baseline + 1);
}

#[test]
fn rejected_callbacks_have_no_effect_and_valid_replay_deduplicates() {
    let store = CallbackStore::open(std::path::Path::new(":memory:")).unwrap();
    let config = IngressConfig::new("test", "local");
    let body = r#"{"idempotency_key":"雪"}"#;
    let send = |auth: &str, tenant: &str, payload: &str| {
        handle(
            &store,
            &config,
            &HttpRequest {
                method: "POST".into(),
                path: "/v1/callbacks".into(),
                headers: vec![
                    ("Authorization".into(), auth.into()),
                    ("X-Ember-Tenant".into(), tenant.into()),
                ],
                body: payload.into(),
            },
        )
        .status
    };
    for (end, _) in body.char_indices() {
        let fragment = &body[..end];
        assert_eq!(send(fragment, "local", body), 401);
        assert_eq!(send("Bearer test", fragment, body), 403);
        assert_eq!(send("Bearer test", "local", fragment), 400);
    }
    for value in corpus() {
        assert_eq!(send(&format!("Bearer test{value}"), "local", body), 401);
        assert_eq!(send("Bearer test", &format!("local{value}"), body), 403);
        assert_eq!(
            send("Bearer test", "local", &format!("{body}]{value}")),
            400
        );
    }
    let large = "x".repeat(MAX_BODY_LEN + 1);
    assert_eq!(send(&large, "local", body), 401);
    assert_eq!(send("Bearer test", &large, body), 403);
    for key in [
        serde_json::json!(null),
        serde_json::json!(""),
        serde_json::json!("é".repeat(MAX_KEY_LEN / 2) + "x"),
    ] {
        let invalid = serde_json::json!({"idempotency_key":key}).to_string();
        assert_eq!(send("Bearer test", "local", &invalid), 400);
    }
    assert_eq!(
        send("Bearer test", "local", &"x".repeat(MAX_BODY_LEN + 1)),
        413
    );
    assert_eq!(store.count().unwrap(), 0);
    assert_eq!(send("Bearer test", "local", body), 202);
    assert_eq!(send("Bearer test", "local", body), 200);
    assert_eq!(store.keys().unwrap(), vec!["雪"]);
    let key = "é".repeat(MAX_KEY_LEN / 2);
    let mut exact = serde_json::json!({"idempotency_key":key}).to_string();
    exact.push_str(&" ".repeat(MAX_BODY_LEN - exact.len()));
    assert_eq!(send("Bearer test", "local", &exact), 202);
    assert_eq!(send("Bearer test", "local", exact.trim_end()), 200);
    let rows = store.rows().unwrap();
    assert_eq!(rows.len(), 2);
    let row = rows.iter().find(|r| r.idempotency_key == key).unwrap();
    assert_eq!(row.payload, exact);
    assert_eq!(row.tenant, "local");
    assert_eq!(row.source, "callback");
}

#[test]
fn approval_binding_replay() {
    let deny = PolicyApprover {
        mode: "deny".into(),
        audit_path: None,
    };
    for value in corpus() {
        let args = serde_json::json!({"path":value}).to_string();
        let exact = bound_args_hash("write", &args, "thread", "call");
        let decoded: serde_json::Value = serde_json::from_str(&args).unwrap();
        assert_eq!(
            bound_args_hash("write", &decoded.to_string(), "thread", "call"),
            exact
        );
        assert_ne!(bound_args_hash("edit", &args, "thread", "call"), exact);
        assert_ne!(
            bound_args_hash("write", &args[..args.len() - 1], "thread", "call"),
            exact
        );
        assert_ne!(bound_args_hash("write", &args, "thread2", "call"), exact);
        assert_ne!(bound_args_hash("write", &args, "thread", "call2"), exact);
        assert_eq!(
            deny.approve_bound_result("write", &args, "thread", "call"),
            Err(ApprovalDenial::Policy)
        );
        assert_eq!(parse_tty_answer(&value), Decision::Deny);
    }
    let ask = PolicyApprover {
        mode: "ask".into(),
        audit_path: None,
    };
    let oversized = "雪".repeat(PROMPT_MAX_CHARS + 1);
    assert_eq!(
        ask.approve_bound_result("write", &oversized, "thread", "call"),
        Err(ApprovalDenial::Unreviewable)
    );
    assert_eq!(parse_tty_answer(" YES\r\n"), Decision::Allow);
    assert_eq!(parse_tty_answer("yes\0"), Decision::Deny);
}

#[test]
fn relative_path_replay() {
    use std::path::Component;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    std::fs::create_dir(&root).unwrap();
    let ws = Workspace::new(root);
    let handle = ws.root_dir().unwrap();
    handle.write("雪", b"inside").unwrap();
    for path in triples([".", "..", "..hidden", "雪", "a", "b", "x y", "a\\b"], "/") {
        if let Ok(rel) = ws.confined_relative_path(&path) {
            assert!(rel
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)));
            if let Ok(bytes) = handle.read(&rel) {
                assert_eq!(bytes, b"inside");
            }
        }
    }
    assert!(ws.confined_relative_path("../outside").is_err());
    let rel = ws.confined_relative_path("./雪").unwrap();
    assert_eq!(handle.read(rel).unwrap(), b"inside");
}

#[cfg(unix)]
#[test]
fn symlink_swap_replay() {
    use std::{fs, os::unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let outside = dir.path().join("outside");
    fs::create_dir_all(root.join("safe")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("雪"), b"sentinel").unwrap();
    symlink("safe", root.join("alias")).unwrap();
    symlink(outside.join("雪"), root.join("file")).unwrap();
    symlink("../outside/new", root.join("dangling")).unwrap();
    let ws = Workspace::new(root.clone());
    let handle = ws.root_dir().unwrap();
    let checked = ws.confined_relative_path("alias/雪").unwrap();
    handle.write(&checked, b"inside").unwrap();
    assert_eq!(handle.read("alias/雪").unwrap(), b"inside");
    // Deterministically replace a checked parent before opening the same path.
    fs::rename(root.join("safe"), root.join("saved")).unwrap();
    symlink("../outside", root.join("safe")).unwrap();
    assert!(handle.read(&checked).is_err());
    assert!(handle.write(&checked, b"changed").is_err());
    for path in ["file", "dangling", "alias/雪", "safe/new", "../outside/雪"] {
        assert!(ws.confined_relative_path(path).is_err(), "{path}");
        assert!(handle.read(path).is_err(), "{path}");
        assert!(handle.write(path, b"changed").is_err(), "{path}");
    }
    assert!(handle.read_dir("alias").is_err());
    assert!(handle.create_dir_all("safe/new/sub").is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(fs::read(outside.join("雪")).unwrap(), b"sentinel");
}

// The legacy wire reader requires a TcpStream. Use only a private loopback
// pair with a finite write and EOF, not a running service or an external peer.
#[test]
fn ingress_wire_replay() {
    use std::{
        io::Write,
        net::{Shutdown, TcpListener, TcpStream},
        time::Duration,
    };
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let parse = |wire: &[u8]| {
        let limit = Duration::from_secs(2);
        let mut tx = TcpStream::connect_timeout(&listener.local_addr().unwrap(), limit).unwrap();
        let (mut rx, peer) = listener.accept().unwrap();
        assert_eq!(peer, tx.local_addr().unwrap());
        tx.set_write_timeout(Some(limit)).unwrap();
        tx.write_all(wire).unwrap();
        tx.shutdown(Shutdown::Write).unwrap();
        ember::ingress::read_request(&mut rx)
    };
    let store = CallbackStore::open(std::path::Path::new(":memory:")).unwrap();
    let config = IngressConfig::new("test", "local");
    let body = r#"{"idempotency_key":"雪"}"#;
    let head = format!("POST /v1/callbacks HTTP/1.1\r\naUtHoRiZaTiOn: Bearer test\r\nX-Ember-Tenant: local\r\nContent-Length: {}\r\n\r\n", body.len());
    let wire = format!("{head}{body}");
    assert!(parse(b"POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n").is_none());
    for end in 0..wire.len() {
        let parsed = parse(&wire.as_bytes()[..end]);
        if end < head.len() {
            assert!(parsed.is_none());
        } else if let Some(request) = parsed {
            assert_eq!(handle(&store, &config, &request).status, 400);
        }
    }
    assert_eq!(store.count().unwrap(), 0);
    let request = parse(wire.as_bytes()).unwrap();
    assert_eq!(request.body, body);
    assert_eq!(handle(&store, &config, &request).status, 202);
    assert_eq!(store.keys().unwrap(), vec!["雪"]);
}
