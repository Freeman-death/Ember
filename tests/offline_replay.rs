//! #153. Replay every proper prefix of fixed synthetic frames, including
//! truncations inside UTF-8 for document formats. No sockets or providers.
use ember::daemon::protocol::{
    parse_request, to_line, IncomingError, MAX_REQUEST_BYTES, PROTOCOL_VERSION,
};
use ember::ingress::{handle, CallbackStore, HttpRequest, IngressConfig, MAX_BODY_LEN};
use ember::workflow::interchange::{
    decode_document, InterchangeError, WorkflowFormat, MAX_DOCUMENT_BYTES,
};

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
    assert_eq!(
        send("Bearer test", "local", &"x".repeat(MAX_BODY_LEN + 1)),
        413
    );
    assert_eq!(store.count().unwrap(), 0);
    assert_eq!(send("Bearer test", "local", body), 202);
    assert_eq!(send("Bearer test", "local", body), 200);
    assert_eq!(store.keys().unwrap(), vec!["雪"]);
}
