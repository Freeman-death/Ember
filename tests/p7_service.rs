//! P7 M1 exit evidence on synthetic jobs only (no real evidence, no worker
//! loop, no deployment):
//! (1) unauthenticated / wrong-token / wrong-tenant refusal on every route
//!     except coarse /healthz;
//! (2) duplicate submission = one job, conflict = no merge;
//! (3) acknowledgement is never completion — `completed` is reachable only
//!     from `running` with a stored result reference;
//! (4) cancel-before-start, retry-cap -> visible dead-letter, expired-scope
//!     drop at pickup, overload backpressure (key not burned);
//! (5) restart persistence of queue states incl. mid-run recovery, and a
//! crash at exactly `max_attempts` dead-letters on reopen (never runs
//! attempt max+1);
//! (6) one real loopback TCP pass through the serve loop;
//! (7) bind-address validation: loopback/private literals only, wildcard/
//! public refused fail-closed at the library and in the binary.

#![cfg(feature = "security")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ember::ingress::{HttpRequest, HttpResponse};
use ember::security_service::{
    handle_service, serve_security, validate_bind_addr, JobState, JobStore, ServiceConfig,
    ServiceError, SubmitJob,
};

const TOKEN: &str = "test-security-service-token-01";
const TENANT: &str = "operator";

fn config() -> ServiceConfig {
    ServiceConfig::new(TOKEN, TENANT)
}

fn store(dir: &Path) -> JobStore {
    JobStore::open(&dir.join("security-service.db")).expect("open store")
}

fn req(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        headers: headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        body: body.to_string(),
    }
}

fn authed(method: &str, path: &str, body: &str) -> HttpRequest {
    req(
        method,
        path,
        &[
            ("authorization", &format!("Bearer {TOKEN}")),
            ("x-ember-tenant", TENANT),
        ],
        body,
    )
}

fn submit_body(key: &str) -> String {
    format!(
        r#"{{"idempotency_key":"{key}","workspace_id":"ws-synthetic","scope_hash":"scope-hash-1","evidence_refs":["ev-fixture-1"],"activity":"triage","budget_profile":"fixture-default"}}"#
    )
}

fn submit_req(_key: &str) -> SubmitJob {
    SubmitJob {
        workspace_id: "ws-synthetic".to_string(),
        scope_hash: "scope-hash-1".to_string(),
        evidence_refs: vec!["ev-fixture-1".to_string()],
        activity: "triage".to_string(),
        budget_profile: "fixture-default".to_string(),
        expires_at: None,
    }
}

fn body_json(resp: &HttpResponse) -> serde_json::Value {
    serde_json::from_str(&resp.body).expect("json body")
}

#[test]
fn p7_unauthenticated_and_wrong_tenant_refused_everywhere_except_healthz() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let body = submit_body("k-auth");

    // No credentials at all: submit/status/result/cancel all 401.
    for (method, path) in [
        ("POST", "/v1/jobs"),
        ("GET", "/v1/jobs"),
        ("GET", "/v1/jobs/some-id"),
        ("GET", "/v1/jobs/some-id/result"),
        ("POST", "/v1/jobs/some-id/cancel"),
    ] {
        let r = handle_service(&s, &cfg, &req(method, path, &[], &body));
        assert_eq!(
            r.status, 401,
            "{method} {path} without token must be 401: {}",
            r.body
        );
    }
    // Wrong token (correct tenant): 401.
    let r = handle_service(
        &s,
        &cfg,
        &req(
            "POST",
            "/v1/jobs",
            &[
                ("authorization", "Bearer wrong-token-0000000000000"),
                ("x-ember-tenant", TENANT),
            ],
            &body,
        ),
    );
    assert_eq!(r.status, 401, "wrong token must be 401: {}", r.body);
    // Correct token, wrong/missing tenant: 403.
    for headers in [
        vec![
            ("authorization", format!("Bearer {TOKEN}").as_str()),
            ("x-ember-tenant", "other-tenant"),
        ],
        vec![("authorization", format!("Bearer {TOKEN}").as_str())],
    ] {
        let r = handle_service(&s, &cfg, &req("POST", "/v1/jobs", &headers, &body));
        assert_eq!(
            r.status, 403,
            "wrong/missing tenant must be 403: {}",
            r.body
        );
    }
    // Nothing was recorded as a job by any refusal.
    assert_eq!(s.count(TENANT).expect("count"), 0);

    // Coarse /healthz is the single unauthenticated route (P7 section 5.1):
    // version/revision only, no tenant, jobs, or results.
    let r = handle_service(&s, &cfg, &req("GET", "/healthz", &[], ""));
    assert_eq!(r.status, 200);
    let v = body_json(&r);
    assert_eq!(v["status"], "ok");
    assert!(v.get("jobs").is_none(), "healthz must not expose jobs: {v}");
    assert!(
        v.get("tenant").is_none(),
        "healthz must not expose tenant: {v}"
    );
}

#[test]
fn p7_acknowledgement_never_claims_completion_and_result_needs_real_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let body = submit_body("k-ack");

    let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &body));
    assert_eq!(r.status, 202, "submit ack: {}", r.body);
    let ack = body_json(&r);
    assert_eq!(ack["state"], "accepted");
    assert_eq!(ack["completed"], false, "ack must never claim completion");
    assert_eq!(ack["recorded_not_completed"], true);
    assert_eq!(ack["result_ref"], serde_json::Value::Null);
    let job_id = ack["job_id"].as_str().expect("job_id").to_string();

    // Status shows queued, still not completed, no result.
    let r = handle_service(&s, &cfg, &authed("GET", &format!("/v1/jobs/{job_id}"), ""));
    assert_eq!(r.status, 200);
    let status = body_json(&r);
    assert_eq!(status["state"], "queued");
    assert_eq!(status["completed"], false);
    assert_eq!(status["result_ref"], serde_json::Value::Null);

    // Result endpoint before completion: 409, state mirrored, no result.
    let r = handle_service(
        &s,
        &cfg,
        &authed("GET", &format!("/v1/jobs/{job_id}/result"), ""),
    );
    assert_eq!(r.status, 409, "result-not-ready must be 409: {}", r.body);
    let v = body_json(&r);
    assert_eq!(v["state"], "queued");
    assert_eq!(v["completed"], false);
    assert_eq!(v["result_ref"], serde_json::Value::Null);

    // Store-level: completion from queued is refused (must claim first),
    // and completion without a result reference is refused from running.
    assert!(matches!(
        s.complete(TENANT, &job_id, "result-ref-1", 2_000),
        Err(ServiceError::InvalidTransition(_))
    ));
    let claimed = s
        .claim_next(TENANT, 4, 1_000)
        .expect("claim")
        .expect("claimed");
    assert_eq!(claimed.state, JobState::Running);
    assert_eq!(claimed.attempts, 1);
    assert!(matches!(
        s.complete(TENANT, &job_id, "  ", 2_000),
        Err(ServiceError::MissingResultRef)
    ));
    let still = s.get(TENANT, &job_id).expect("get").expect("job");
    assert_eq!(
        still.state,
        JobState::Running,
        "refused completion changes nothing"
    );
    assert!(!still.is_completed());

    // Only now, from running with a real result ref, may completion exist.
    let done = s
        .complete(TENANT, &job_id, "result-ref-1", 2_000)
        .expect("complete");
    assert!(done.is_completed());
    let r = handle_service(
        &s,
        &cfg,
        &authed("GET", &format!("/v1/jobs/{job_id}/result"), ""),
    );
    assert_eq!(r.status, 200);
    let v = body_json(&r);
    assert_eq!(v["state"], "completed");
    assert_eq!(v["completed"], true);
    assert_eq!(v["result_ref"], "result-ref-1");
}

#[test]
fn p7_duplicate_submission_is_one_job_and_conflicts_never_merge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let body = submit_body("k-dup");

    let first = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &body));
    assert_eq!(first.status, 202);
    let job_id = body_json(&first)["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    // Identical replay: same job, duplicate flag, still one recorded job.
    let replay = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &body));
    assert_eq!(replay.status, 200, "replay: {}", replay.body);
    let v = body_json(&replay);
    assert_eq!(v["job_id"], job_id);
    assert_eq!(v["duplicate"], true);
    assert_eq!(v["completed"], false);
    assert_eq!(s.count(TENANT).expect("count"), 1);

    // Same key, changed scope (different fingerprint): 409, no new job.
    let changed = body.replace("scope-hash-1", "scope-hash-2");
    let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &changed));
    assert_eq!(
        r.status, 409,
        "changed-scope replay must conflict: {}",
        r.body
    );
    assert_eq!(s.count(TENANT).expect("count"), 1);

    // Store-level cross-tenant: same key under another tenant conflicts.
    assert!(matches!(
        s.submit("other-tenant", "k-dup", &submit_req("k-dup"), 3, 100, 1_000),
        Err(ServiceError::Conflict)
    ));
    assert_eq!(s.count(TENANT).expect("count"), 1);
    assert_eq!(s.count("other-tenant").expect("count"), 0);
}

#[test]
fn p7_wrong_tenant_job_access_is_not_found_and_unsupported_activity_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", "/v1/jobs", &submit_body("k-scoped")),
    );
    assert_eq!(r.status, 202);
    let job_id = body_json(&r)["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    // A config bound to a different tenant (valid auth for that tenant)
    // cannot see or touch the first tenant's job.
    let other = ServiceConfig::new(TOKEN, "other-tenant");
    for (method, path) in [
        ("GET", format!("/v1/jobs/{job_id}").as_str()),
        ("GET", format!("/v1/jobs/{job_id}/result").as_str()),
        ("POST", format!("/v1/jobs/{job_id}/cancel").as_str()),
    ] {
        let r = handle_service(
            &s,
            &other,
            &req(
                method,
                path,
                &[
                    ("authorization", &format!("Bearer {TOKEN}")),
                    ("x-ember-tenant", "other-tenant"),
                ],
                "",
            ),
        );
        assert_eq!(r.status, 404, "cross-tenant {method} {path}: {}", r.body);
    }
    let job = s.get(TENANT, &job_id).expect("get").expect("job");
    assert_eq!(
        job.state,
        JobState::Queued,
        "cross-tenant probes change nothing"
    );

    // Unsupported activity: refused at submit, nothing recorded.
    let bad = submit_body("k-bad-activity").replace("\"triage\"", "\"exfiltrate\"");
    let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &bad));
    assert_eq!(r.status, 400, "unsupported activity: {}", r.body);
    assert_eq!(s.count(TENANT).expect("count"), 1);
}

#[test]
fn p7_cancel_before_start_is_terminal_and_never_claimable_or_completable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", "/v1/jobs", &submit_body("k-cancel")),
    );
    let job_id = body_json(&r)["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();

    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", &format!("/v1/jobs/{job_id}/cancel"), ""),
    );
    assert_eq!(r.status, 200, "cancel: {}", r.body);
    let v = body_json(&r);
    assert_eq!(v["state"], "cancelled");
    assert_eq!(v["attempts"], 0);
    assert_eq!(v["completed"], false);
    assert!(v["finished_at"].is_number());

    // Worker start afterwards never picks it up; completion is refused.
    assert!(s.claim_next(TENANT, 4, 9_999).expect("claim").is_none());
    assert!(matches!(
        s.complete(TENANT, &job_id, "result-ref-late", 10_000),
        Err(ServiceError::InvalidTransition(_))
    ));

    // Repeat cancel is idempotent; cancelling a completed job conflicts.
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", &format!("/v1/jobs/{job_id}/cancel"), ""),
    );
    assert_eq!(r.status, 200);
    assert_eq!(body_json(&r)["state"], "cancelled");

    let done = s
        .submit(
            TENANT,
            "k-cancel-control",
            &submit_req("k-cancel-control"),
            3,
            100,
            100,
        )
        .expect("submit control");
    let claimed = s
        .claim_next(TENANT, 4, 200)
        .expect("claim")
        .expect("claimed");
    assert_eq!(claimed.job_id, done.job.job_id);
    s.complete(TENANT, &claimed.job_id, "result-ref-control", 300)
        .expect("complete control");
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", &format!("/v1/jobs/{}/cancel", claimed.job_id), ""),
    );
    assert_eq!(
        r.status, 409,
        "cancel of completed must conflict: {}",
        r.body
    );
    let after = s.get(TENANT, &claimed.job_id).expect("get").expect("job");
    assert!(after.is_completed());
}

#[test]
fn p7_retry_cap_lands_in_visible_dead_letter_after_exactly_max_attempts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let out = s
        .submit(TENANT, "k-retry", &submit_req("k-retry"), 3, 100, 100)
        .expect("submit");
    let job_id = out.job.job_id;

    // Attempt 1 at t=100 fails transiently; backoff (5s) gates re-claim.
    let c1 = s.claim_next(TENANT, 4, 100).expect("claim").expect("job");
    assert_eq!(c1.attempts, 1);
    let f1 = s
        .fail_transient(TENANT, &job_id, "store_busy", 100)
        .expect("fail");
    assert_eq!(f1.state, JobState::Queued);
    assert_eq!(f1.last_error_class.as_deref(), Some("store_busy"));
    assert!(
        s.claim_next(TENANT, 4, 104).expect("claim").is_none(),
        "backoff not due"
    );

    // Attempt 2 at t=105 fails; backoff (30s) gates re-claim.
    let c2 = s.claim_next(TENANT, 4, 105).expect("claim").expect("job");
    assert_eq!(c2.attempts, 2);
    s.fail_transient(TENANT, &job_id, "store_busy", 105)
        .expect("fail");
    assert!(
        s.claim_next(TENANT, 4, 134).expect("claim").is_none(),
        "backoff not due"
    );

    // Attempt 3 exhausts the cap: dead-lettered, visible with class + hash.
    let c3 = s.claim_next(TENANT, 4, 135).expect("claim").expect("job");
    assert_eq!(c3.attempts, 3);
    let f3 = s
        .fail_transient(TENANT, &job_id, "store_busy", 135)
        .expect("fail");
    assert_eq!(f3.state, JobState::DeadLettered);
    assert_eq!(f3.attempts, 3);
    assert_eq!(f3.last_error_class.as_deref(), Some("store_busy"));
    assert!(!f3.is_completed());
    assert!(f3.finished_at.is_some());
    assert_eq!(f3.result_ref, None);

    let dead = s.dead_letters(TENANT).expect("dead letters");
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].job_id, job_id);
    assert_eq!(
        dead[0].request_hash.len(),
        64,
        "payload hash visible, not content"
    );

    // No fourth attempt ever, however far the clock advances.
    assert!(s.claim_next(TENANT, 4, 1_000_000).expect("claim").is_none());

    // Deterministic failure is terminal `failed`, never retried/dead-lettered.
    let det = s
        .submit(TENANT, "k-det", &submit_req("k-det"), 3, 100, 200)
        .expect("submit det");
    let claimed = s.claim_next(TENANT, 4, 200).expect("claim").expect("job");
    assert_eq!(claimed.job_id, det.job.job_id);
    let failed = s
        .fail_deterministic(TENANT, &det.job.job_id, "unsupported_format", 210)
        .expect("fail det");
    assert_eq!(failed.state, JobState::Failed);
    assert!(s.claim_next(TENANT, 4, 1_000_000).expect("claim").is_none());
}

#[test]
fn p7_expired_scope_jobs_drop_at_pickup_without_consuming_attempts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let mut req = submit_req("k-expired");
    req.expires_at = Some(1_000);
    let out = s
        .submit(TENANT, "k-expired", &req, 3, 100, 900)
        .expect("submit");
    assert_eq!(out.job.state, JobState::Queued);

    // Pickup after expiry: dropped, attempt counter untouched, no result.
    assert!(s.claim_next(TENANT, 4, 1_001).expect("claim").is_none());
    let dropped = s.get(TENANT, &out.job.job_id).expect("get").expect("job");
    assert_eq!(dropped.state, JobState::ExpiredDropped);
    assert_eq!(dropped.attempts, 0);
    assert_eq!(dropped.last_error_class.as_deref(), Some("scope_expired"));
    assert!(!dropped.is_completed());
    assert!(dropped.finished_at.is_some());

    // Sweep path: a job expiring while queued drops via sweep_expired too.
    let mut req2 = submit_req("k-expired-2");
    req2.expires_at = Some(500);
    let out2 = s
        .submit(TENANT, "k-expired-2", &req2, 3, 100, 400)
        .expect("submit");
    assert_eq!(s.sweep_expired(TENANT, 501).expect("sweep"), 1);
    let dropped2 = s.get(TENANT, &out2.job.job_id).expect("get").expect("job");
    assert_eq!(dropped2.state, JobState::ExpiredDropped);
}

#[test]
fn p7_overload_refuses_with_backpressure_and_does_not_burn_the_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let mut cfg = config();
    cfg.max_queued = 2;

    for key in ["k-over-1", "k-over-2"] {
        let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &submit_body(key)));
        assert_eq!(r.status, 202, "{key}: {}", r.body);
    }
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", "/v1/jobs", &submit_body("k-over-3")),
    );
    assert_eq!(r.status, 429, "overload must backpressure: {}", r.body);
    assert_eq!(body_json(&r)["error_class"], "queue-overload");
    assert_eq!(s.count(TENANT).expect("count"), 2);

    // Drain both; the refused key was never bound, so it now succeeds.
    while let Some(job) = s.claim_next(TENANT, 4, 1_000).expect("claim") {
        s.complete(TENANT, &job.job_id, "result-ref-drain", 1_100)
            .expect("drain complete");
    }
    let r = handle_service(
        &s,
        &cfg,
        &authed("POST", "/v1/jobs", &submit_body("k-over-3")),
    );
    assert_eq!(r.status, 202, "post-drain resubmit: {}", r.body);
    assert_eq!(s.count(TENANT).expect("count"), 3);
}

#[test]
fn p7_completed_replay_returns_stored_result_once_and_never_reruns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());
    let cfg = config();
    let body = submit_body("k-once");
    let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &body));
    let job_id = body_json(&r)["job_id"]
        .as_str()
        .expect("job_id")
        .to_string();
    let claimed = s.claim_next(TENANT, 4, 100).expect("claim").expect("job");
    s.complete(TENANT, &job_id, "result-ref-once", 200)
        .expect("complete");
    assert_eq!(claimed.attempts, 1);

    // Replay after completion: same job/result, attempts unchanged (no re-run).
    let r = handle_service(&s, &cfg, &authed("POST", "/v1/jobs", &body));
    assert_eq!(r.status, 200);
    let v = body_json(&r);
    assert_eq!(v["job_id"], job_id);
    assert_eq!(v["completed"], true);
    assert_eq!(v["result_ref"], "result-ref-once");
    assert_eq!(v["attempts"], 1);
    assert_eq!(s.count(TENANT).expect("count"), 1);
    assert!(s.claim_next(TENANT, 4, 1_000_000).expect("claim").is_none());
}

#[test]
fn p7_restart_persistence_preserves_states_and_recovers_mid_run_jobs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("security-service.db");

    // Queue two jobs; claim the first so it is mid-run at "restart".
    let job_a;
    let job_b;
    {
        let s = JobStore::open(&db).expect("open");
        job_a = s
            .submit(
                TENANT,
                "k-restart-a",
                &submit_req("k-restart-a"),
                3,
                100,
                100,
            )
            .expect("submit a")
            .job
            .job_id;
        job_b = s
            .submit(
                TENANT,
                "k-restart-b",
                &submit_req("k-restart-b"),
                3,
                100,
                101,
            )
            .expect("submit b")
            .job
            .job_id;
        let claimed = s.claim_next(TENANT, 4, 200).expect("claim").expect("job");
        assert_eq!(claimed.job_id, job_a, "oldest job claims first");
        assert_eq!(claimed.state, JobState::Running);
    }

    // Reopen (restart): queued stays queued; running recovers to queued
    // with the interrupted attempt counted and no completion invented.
    let s = JobStore::open(&db).expect("reopen");
    let a = s.get(TENANT, &job_a).expect("get").expect("job a");
    assert_eq!(a.state, JobState::Queued);
    assert_eq!(a.attempts, 1);
    assert_eq!(a.last_error_class.as_deref(), Some("worker_interrupted"));
    assert!(!a.is_completed());
    assert_eq!(a.result_ref, None);
    let b = s.get(TENANT, &job_b).expect("get").expect("job b");
    assert_eq!(b.state, JobState::Queued);
    assert_eq!(b.attempts, 0);

    // Both jobs still traverse to completion exactly once after restart.
    // Recovery clears next_attempt_at, so the synthetic timeline applies.
    let again = s.claim_next(TENANT, 4, 300).expect("claim").expect("job");
    assert_eq!(again.job_id, job_a);
    assert_eq!(
        again.attempts, 2,
        "recovery does not invent or refund attempts"
    );
    s.complete(TENANT, &job_a, "result-ref-restart", 400)
        .expect("complete a");
    let a = s.get(TENANT, &job_a).expect("get").expect("job a");
    assert!(a.is_completed());
    let b = s.get(TENANT, &job_b).expect("get").expect("job b");
    assert_eq!(
        b.state,
        JobState::Queued,
        "completing one job never completes another"
    );
    assert!(!b.is_completed());
}

#[test]
fn p7_real_loopback_tcp_submit_and_status_round_trip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let handle = std::thread::spawn({
        let stop = Arc::clone(&stop);
        let store = Arc::new(store(dir.path()));
        let cfg = Arc::new(config());
        move || serve_security(&listener, &store, &cfg, &stop)
    });

    let raw = |request: &str| -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        stream.write_all(request.as_bytes()).expect("write");
        let mut resp = String::new();
        stream.read_to_string(&mut resp).expect("read");
        resp
    };

    let body = submit_body("k-tcp");
    let resp = raw(&format!(
        "POST /v1/jobs HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {TOKEN}\r\nx-ember-tenant: {TENANT}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    ));
    assert!(resp.starts_with("HTTP/1.1 202"), "tcp submit: {resp}");
    assert!(
        resp.contains("\"completed\":false"),
        "ack honesty over TCP: {resp}"
    );
    assert!(
        resp.contains("\"recorded_not_completed\":true"),
        "ack label: {resp}"
    );

    let resp = raw("POST /v1/jobs HTTP/1.1\r\nhost: localhost\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
    assert!(
        resp.starts_with("HTTP/1.1 401"),
        "tcp unauthenticated: {resp}"
    );

    let resp = raw("GET /healthz HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 200"), "tcp healthz: {resp}");

    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(addr);
    handle.join().expect("serve thread");
}

/// Regression (review round 1, BLOCKING-1): a worker that crashes mid-run
/// on the FINAL attempt must dead-letter on restart — the old recovery
/// requeued it to attempts==max, and the next claim ran attempt max+1,
/// so a crash-looping worker executed the job unboundedly and never
/// dead-lettered. Now recovery dead-letters attempts>=max visibly and no
/// layer ever increments past the snapshot cap.
#[test]
fn p7_crash_at_exactly_max_attempts_dead_letters_on_restart_never_runs_max_plus_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("security-service.db");

    let job_id;
    {
        let s = JobStore::open(&db).expect("open");
        job_id = s
            .submit(
                TENANT,
                "k-crash-max",
                &submit_req("k-crash-max"),
                3,
                100,
                100,
            )
            .expect("submit")
            .job
            .job_id;
        // Attempts 1 and 2 fail transiently (backoff 5s, then 30s).
        let c1 = s.claim_next(TENANT, 4, 100).expect("claim").expect("job");
        assert_eq!(c1.attempts, 1);
        s.fail_transient(TENANT, &job_id, "store_busy", 100)
            .expect("fail 1");
        let c2 = s.claim_next(TENANT, 4, 105).expect("claim").expect("job");
        assert_eq!(c2.attempts, 2);
        s.fail_transient(TENANT, &job_id, "store_busy", 105)
            .expect("fail 2");
        // Attempt 3 (the cap) starts, then the worker "crashes": the store
        // is dropped with the job still `running` at attempts==max.
        let c3 = s.claim_next(TENANT, 4, 135).expect("claim").expect("job");
        assert_eq!(c3.attempts, 3);
        assert_eq!(c3.state, JobState::Running);
    }

    // Restart: recovery must dead-letter it, not requeue it.
    let s = JobStore::open(&db).expect("reopen");
    let crashed = s.get(TENANT, &job_id).expect("get").expect("job");
    assert_eq!(
        crashed.state,
        JobState::DeadLettered,
        "crash at attempts==max must dead-letter on reopen (was: requeued, then ran attempt 4)"
    );
    assert_eq!(
        crashed.attempts, 3,
        "attempts never exceed the snapshot cap"
    );
    assert_eq!(
        crashed.last_error_class.as_deref(),
        Some("worker_interrupted")
    );
    assert!(crashed.finished_at.is_some());
    assert_eq!(crashed.result_ref, None);
    assert!(!crashed.is_completed());

    // Visible in dead letters, and no fourth attempt ever happens.
    let dead = s.dead_letters(TENANT).expect("dead letters");
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].job_id, job_id);
    assert!(s.claim_next(TENANT, 4, 1_000_000).expect("claim").is_none());
    let after = s.get(TENANT, &job_id).expect("get").expect("job");
    assert_eq!(after.state, JobState::DeadLettered);
    assert_eq!(after.attempts, 3);

    // A second restart keeps it dead-lettered at exactly the cap.
    drop(s);
    let s = JobStore::open(&db).expect("reopen twice");
    let again = s.get(TENANT, &job_id).expect("get").expect("job");
    assert_eq!(again.state, JobState::DeadLettered);
    assert_eq!(again.attempts, 3);
    assert!(s.claim_next(TENANT, 4, 2_000_000).expect("claim").is_none());
}

/// Review round 1, REQUIRED-2: the bind address is validated fail-closed
/// (loopback / RFC1918 private / link-local literals only, per P7 section
/// 5.x loopback-or-private); wildcard and public binds are refused at the
/// library layer and by the binary before any socket is bound.
#[test]
fn p7_bind_address_validation_refuses_wildcard_and_public() {
    for ok in [
        "127.0.0.1:8090",
        "[::1]:8090",
        "192.168.1.10:8090",
        "10.0.0.5:8090",
        "172.16.0.2:8090",
        "172.31.255.254:8090",
        "169.254.1.1:8090",
        "[fd00::1]:8090",
        "[fe80::1]:8090",
    ] {
        assert!(
            validate_bind_addr(ok).is_ok(),
            "loopback/private/link-local must be accepted: {ok}"
        );
    }
    for bad in [
        "0.0.0.0:8090",
        "[::]:8090",
        "8.8.8.8:8090",
        "203.0.113.5:8090",
        "172.32.0.1:8090", // just outside RFC1918 172.16/12
        "localhost:8090",  // hostname: refused, never resolved
        "127.0.0.1",       // no port
        "",
    ] {
        assert!(
            matches!(validate_bind_addr(bad), Err(ServiceError::BadConfig(_))),
            "wildcard/public/malformed must be refused: {bad:?} -> {:?}",
            validate_bind_addr(bad)
        );
    }

    // The binary itself refuses a wildcard bind fail-closed (exit 2)
    // instead of listening on all interfaces.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_ember-security-service"))
        .args(["--addr", "0.0.0.0:18099"])
        .env("EMBER_SECURITY_SERVICE_TOKEN", TOKEN)
        .env("EMBER_SECURITY_SERVICE_DB", dir.path().join("svc.db"))
        .env_remove("EMBER_SECURITY_SERVICE_ADDR")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn binary");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => break,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            None => {
                let _ = child.kill();
                panic!("binary did not exit promptly on wildcard bind refusal");
            }
        }
    }
    let out = child.wait_with_output().expect("wait output");
    assert_eq!(
        out.status.code(),
        Some(2),
        "wildcard bind must exit 2: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to start"),
        "binary must refuse fail-closed: {stderr}"
    );
}

/// Boundary semantics (review suggestion): the per-tenant running cap
/// blocks a claim while another job runs, and a job expiring at exactly
/// `expires_at == now` is dropped at pickup (expiry is inclusive).
#[test]
fn p7_running_cap_and_expiry_equality_boundaries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = store(dir.path());

    // Running cap = 1: first claim runs, second claim is refused (None)
    // while the first is running; the queued job is untouched.
    let a = s
        .submit(TENANT, "k-cap-a", &submit_req("k-cap-a"), 3, 100, 100)
        .expect("submit a")
        .job;
    let b = s
        .submit(TENANT, "k-cap-b", &submit_req("k-cap-b"), 3, 100, 101)
        .expect("submit b")
        .job;
    let first = s.claim_next(TENANT, 1, 200).expect("claim").expect("job");
    assert_eq!(first.job_id, a.job_id);
    assert!(
        s.claim_next(TENANT, 1, 201).expect("claim").is_none(),
        "running cap reached: no second claim"
    );
    let b_now = s.get(TENANT, &b.job_id).expect("get").expect("job b");
    assert_eq!(b_now.state, JobState::Queued);
    assert_eq!(b_now.attempts, 0);
    // Freeing the running slot (completion) lets the next claim proceed.
    s.complete(TENANT, &a.job_id, "result-ref-cap", 202)
        .expect("complete a");
    let second = s.claim_next(TENANT, 1, 203).expect("claim").expect("job");
    assert_eq!(second.job_id, b.job_id);

    // Expiry equality: expires_at == pickup time drops the job.
    let mut req = submit_req("k-exp-eq");
    req.expires_at = Some(1_000);
    let exp = s
        .submit(TENANT, "k-exp-eq", &req, 3, 100, 900)
        .expect("submit exp")
        .job;
    assert!(s.claim_next(TENANT, 4, 1_000).expect("claim").is_none());
    let dropped = s.get(TENANT, &exp.job_id).expect("get").expect("job");
    assert_eq!(dropped.state, JobState::ExpiredDropped);
    assert_eq!(dropped.attempts, 0);
}
