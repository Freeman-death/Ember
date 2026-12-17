//! P2 exit-evidence tests (docs/P2.md §9): e2e pilot, failure blocks,
//! revision-change invalidation, staging hash read-back, service brief
//! private preview with separate external actions, bounded rework.

#[path = "p2_workflows/commands.rs"]
mod commands;
#[path = "p2_workflows/graph.rs"]
mod graph;

use ember::config::WorkflowConfig;
use ember::store::Db;
use ember::workflow;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn fixture_app() -> (TempDir, Db, PathBuf, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let app = tmp.path().join("app");
    std::fs::create_dir_all(app.join("sub")).expect("app dirs");
    std::fs::write(app.join("app.txt"), "hello pilot\n").expect("app.txt");
    std::fs::write(app.join("sub").join("nested.txt"), "nested\n").expect("nested");
    let db = Db::open(&tmp.path().join("data").join("ember.db")).expect("db");
    let store = tmp.path().join("data").join("workflow");
    (tmp, db, app, store)
}

fn pass_test(db: &Db, run: &str, app: &Path, store: &Path) {
    let ev = workflow::run_test_evidence(
        db,
        run,
        "cat app.txt && cat sub/nested.txt",
        app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("test evidence");
    assert_eq!(ev.status, "pass", "log: {:?}", ev.log_path);
    assert!(ev.log_path.as_ref().is_some_and(|p| Path::new(p).exists()));
}

fn pass_review(db: &Db, run: &str) {
    let ev = workflow::record_review_evidence(
        db,
        run,
        "reviewer-9",
        "pass",
        "diff matches spec",
        &WorkflowConfig::default(),
    )
    .expect("review evidence");
    assert_eq!(ev.status, "pass");
}

fn gated_app_run(db: &Db, app: &Path, store: &Path) -> (String, String) {
    let run = workflow::create_run(db, "app", "pilot app", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(db, &run, app, store).expect("snapshot");
    pass_test(db, &run, app, store);
    pass_review(db, &run);
    (run, rev)
}

#[test]
fn sha256_known_vectors() {
    assert_eq!(
        workflow::sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        workflow::sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        workflow::sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    // NIST multi-block vector: 1,000,000 x 'a' (T00 Q3).
    assert_eq!(
        workflow::sha256_hex(&vec![b'a'; 1_000_000]),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

/// T00 Q3 golden: the revision hash of a fixed manifest must be
/// byte-identical before/after replacing the hand-rolled SHA-256 with
/// the `sha2` crate. Value computed from the pre-refactor canonical
/// encoding `path \0 size \0 sha256 \n` (verified against hashlib).
#[test]
fn revision_hash_golden_unchanged() {
    let entries = vec![
        workflow::ManifestEntry {
            path: "a.txt".into(),
            size: 6,
            sha256: workflow::sha256_hex(b"hello\n"),
        },
        workflow::ManifestEntry {
            path: "dir/b.txt".into(),
            size: 5,
            sha256: workflow::sha256_hex(b"world"),
        },
    ];
    assert_eq!(
        entries[0].sha256,
        "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
    );
    assert_eq!(
        workflow::revision_hash(&entries),
        "e111c20d475b24eb6a398cb56670f42c7ba8558f18409c3281dbf71acf714355"
    );
}

// Exit evidence (1): one pilot end-to-end
// design->build->test->review->approve->staging-deploy on a disposable app.
#[test]
fn e2e_pilot_app_design_to_staging_deploy() {
    let (_tmp, db, app, store) = fixture_app();
    let (run, rev) = gated_app_run(&db, &app, &store);

    let stages = db.list_workflow_stages(&run).expect("stages");
    let keys: Vec<&str> = stages.iter().map(|s| s.stage_key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "design",
            "build",
            "test",
            "review",
            "approve",
            "staging_deploy"
        ]
    );
    assert!(stages.iter().all(|s| s.template_version == 1));

    let approval =
        workflow::approve(&db, &run, "staging_deploy", "operator", &rev).expect("approve");
    assert!(approval > 0);

    let staging_root = store.join("staging");
    let dep = workflow::promote_to_staging(&db, &run, &staging_root).expect("promote");
    assert_eq!(dep.environment, "staging");
    assert_eq!(dep.revision_hash, rev);
    assert_eq!(dep.verified_hash.as_deref(), Some(rev.as_str()));

    // Staged bytes are byte-identical to the disposable source.
    let staged = staging_root.join(&run);
    assert_eq!(
        std::fs::read(staged.join("app.txt")).expect("staged app"),
        b"hello pilot\n"
    );
    assert_eq!(
        std::fs::read_to_string(staged.join("sub").join("nested.txt")).expect("staged nested"),
        "nested\n"
    );

    let summary = workflow::status_summary(&db, &run).expect("status");
    assert!(summary.contains("status=deployed"), "{summary}");
    assert!(
        summary.contains(&format!("artifact_revision={rev}")),
        "{summary}"
    );
}

// Exit evidence (2a): a failed test blocks release.
// Cause-isolated: a passing review for the current revision is already
// on record when the latest test evidence turns fail, so the test gate
// is the only thing that can block approve/promote.
#[test]
fn failed_test_blocks_approve_and_promote() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    pass_test(&db, &run, &app, &store);
    pass_review(&db, &run);

    // Re-snapshot the identical tree: same revision, stages reset to
    // test (history stays), so a new failing test can supersede the
    // passing one while the passing review remains the latest review.
    let rev_again = workflow::snapshot_artifact(&db, &run, &app, &store).expect("re-snapshot");
    assert_eq!(rev_again, rev, "identical tree must keep the same revision");
    let ev = workflow::run_test_evidence(
        &db,
        &run,
        "echo boom; exit 3",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("failed test evidence is still recorded");
    assert_eq!(ev.status, "fail");
    assert_eq!(ev.exit_code, Some(3));

    // Isolation proof: latest review for this revision is still pass,
    // latest test is fail — only the test gate can be the blocker.
    let evidence = db.list_workflow_evidence(&run).expect("evidence");
    let latest_review = evidence
        .iter()
        .filter(|e| e.kind == "review" && e.revision_hash == rev)
        .max_by_key(|e| e.id)
        .expect("review evidence exists");
    assert_eq!(latest_review.status, "pass");
    let latest_test = evidence
        .iter()
        .filter(|e| e.kind == "test" && e.revision_hash == rev)
        .max_by_key(|e| e.id)
        .expect("test evidence exists");
    assert_eq!(latest_test.status, "fail");

    let err = workflow::approve(&db, &run, "staging_deploy", "operator", &rev)
        .expect_err("failed test must block approval");
    assert!(err.to_string().contains("latest test evidence"), "{err}");
    assert!(err.to_string().contains("is fail"), "{err}");
    let err = workflow::promote_to_staging(&db, &run, &store.join("staging"))
        .expect_err("failed test must block promotion");
    assert!(err.to_string().contains("latest test evidence"), "{err}");
    assert!(db
        .list_workflow_approvals(&run)
        .expect("approvals")
        .is_empty());
    assert!(db
        .list_staging_deployments(&run)
        .expect("deployments")
        .is_empty());

    // Positive control: after bounded rework, gates pass and release works.
    pass_test(&db, &run, &app, &store);
    pass_review(&db, &run);
    workflow::approve(&db, &run, "staging_deploy", "operator", &rev).expect("approve after fix");
    workflow::promote_to_staging(&db, &run, &store.join("staging")).expect("promote after fix");
}

// Exit evidence (2b): a failed review blocks release.
#[test]
fn failed_review_blocks_approve_and_promote() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    pass_test(&db, &run, &app, &store);
    let ev = workflow::record_review_evidence(
        &db,
        &run,
        "reviewer-9",
        "fail",
        "missing spec section",
        &WorkflowConfig::default(),
    )
    .expect("failed review recorded");
    assert_eq!(ev.status, "fail");

    let err = workflow::approve(&db, &run, "staging_deploy", "operator", &rev)
        .expect_err("failed review must block approval");
    assert!(err.to_string().contains("blocked"), "{err}");
    assert!(err.to_string().contains("latest review evidence"), "{err}");
    // Cause-isolated promotion arm: latest test is pass, so the review
    // gate (not missing approval, not the test gate) is the blocker.
    let evidence = db.list_workflow_evidence(&run).expect("evidence");
    let latest_test = evidence
        .iter()
        .filter(|e| e.kind == "test" && e.revision_hash == rev)
        .max_by_key(|e| e.id)
        .expect("test evidence exists");
    assert_eq!(latest_test.status, "pass");
    let err = workflow::promote_to_staging(&db, &run, &store.join("staging"))
        .expect_err("failed review must block promotion");
    assert!(err.to_string().contains("latest review evidence"), "{err}");
    assert!(err.to_string().contains("blocked"), "{err}");
    assert!(db
        .list_staging_deployments(&run)
        .expect("deployments")
        .is_empty());
    assert_eq!(
        workflow::get_run(&db, &run).expect("run").rework_attempts,
        1
    );
}

// Exit evidence (3): changing the artifact revision invalidates prior approval.
#[test]
fn revision_change_invalidates_prior_approval() {
    let (_tmp, db, app, store) = fixture_app();
    let (run, rev1) = gated_app_run(&db, &app, &store);
    workflow::approve(&db, &run, "staging_deploy", "operator", &rev1).expect("approve rev1");

    std::fs::write(app.join("app.txt"), "hello pilot v2\n").expect("change");
    let rev2 = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot rev2");
    assert_ne!(rev1, rev2);

    // The old approval names rev1 only. Approving the stale revision
    // directly is refused as a stale approval.
    let err = workflow::approve(&db, &run, "staging_deploy", "operator", &rev1)
        .expect_err("approving a stale revision must fail");
    assert!(err.to_string().contains("stale approval"), "{err}");

    // Cause-isolated promotion arm: gate rev2 fully (test+review pass
    // for rev2) while holding NO approval for rev2 — the only approval
    // on record names rev1. Promotion must now fail specifically on
    // the missing current-revision approval, not on the gates.
    pass_test(&db, &run, &app, &store);
    pass_review(&db, &run);
    assert!(
        workflow::approval_for(&db, &run, "staging_deploy", &rev2)
            .expect("approvals lookup")
            .is_none(),
        "no approval may exist for rev2 yet"
    );
    assert!(
        workflow::approval_for(&db, &run, "staging_deploy", &rev1)
            .expect("approvals lookup")
            .is_some(),
        "the rev1 approval still exists but is stale for rev2"
    );
    let err = workflow::promote_to_staging(&db, &run, &store.join("staging"))
        .expect_err("stale approval must not promote rev2");
    assert!(
        err.to_string()
            .contains("no staging_deploy approval for current revision"),
        "{err}"
    );
    assert!(err.to_string().contains(&rev2), "{err}");
    assert!(db
        .list_staging_deployments(&run)
        .expect("deployments")
        .is_empty());

    workflow::approve(&db, &run, "staging_deploy", "operator", &rev2).expect("approve rev2");
    let dep =
        workflow::promote_to_staging(&db, &run, &store.join("staging")).expect("promote rev2");
    assert_eq!(dep.verified_hash.as_deref(), Some(rev2.as_str()));
}

// Exit evidence (4): verified staging deployment matches the approved
// artifact revision (hash/manifest read-back); tampering is detected.
#[test]
fn staging_readback_hash_matches_and_tamper_detected() {
    let (_tmp, db, app, store) = fixture_app();
    let (run, rev) = gated_app_run(&db, &app, &store);
    workflow::approve(&db, &run, "staging_deploy", "operator", &rev).expect("approve");
    let staging_root = store.join("staging");
    workflow::promote_to_staging(&db, &run, &staging_root).expect("promote");
    assert_eq!(
        workflow::verify_staging(&db, &run, &staging_root).expect("verify"),
        rev
    );

    let staged_file = staging_root.join(&run).join("app.txt");
    std::fs::write(&staged_file, "tampered\n").expect("tamper");
    let err = workflow::verify_staging(&db, &run, &staging_root)
        .expect_err("tampered staging tree must fail read-back");
    assert!(err.to_string().contains("mismatch"), "{err}");

    std::fs::write(&staged_file, "hello pilot\n").expect("restore");
    assert_eq!(
        workflow::verify_staging(&db, &run, &staging_root).expect("verify restored"),
        rev
    );
}

// Exit evidence (5): one service brief through the same approval pattern
// with private preview; send/publish/dns are separate authorized actions.
#[test]
fn service_brief_private_preview_and_separate_external_actions() {
    let tmp = TempDir::new().expect("tempdir");
    let app = tmp.path().join("landing");
    std::fs::create_dir_all(&app).expect("landing dir");
    std::fs::write(app.join("index.html"), "<h1>client</h1>\n").expect("index");
    let db = Db::open(&tmp.path().join("data").join("ember.db")).expect("db");
    let store = tmp.path().join("data").join("workflow");

    let run = workflow::create_run(&db, "service", "landing page", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    workflow::run_test_evidence(
        &db,
        &run,
        "grep -q client index.html",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("checks");
    pass_review(&db, &run);

    let preview_root = store.join("previews");
    let err = workflow::create_private_preview(&db, &run, &preview_root)
        .expect_err("preview before its own approval must be blocked");
    assert!(err.to_string().contains("blocked"), "{err}");

    workflow::approve(&db, &run, "private_preview", "operator", &rev).expect("approve preview");
    let dest = workflow::create_private_preview(&db, &run, &preview_root).expect("preview");
    assert_eq!(
        std::fs::read_to_string(dest.join("index.html")).expect("preview index"),
        "<h1>client</h1>\n"
    );
    let sidecar = std::fs::read_to_string(store.join("previews").join(format!("{run}.json")))
        .expect("preview sidecar");
    assert!(sidecar.contains("\"visibility\": \"private\""), "{sidecar}");
    assert!(sidecar.contains(&rev), "{sidecar}");
    // Idempotent per (run, revision).
    let again = workflow::create_private_preview(&db, &run, &preview_root).expect("preview again");
    assert_eq!(again, dest);

    // A preview approval authorizes no external action.
    for action in ["send", "publish", "dns"] {
        let err = workflow::authorize_external_action(&db, &run, action)
            .expect_err("each external action needs its own approval");
        assert!(err.to_string().contains("separate authorization"), "{err}");
    }
    workflow::approve(&db, &run, "publish", "operator", &rev).expect("approve publish");
    let rec = workflow::authorize_external_action(&db, &run, "publish").expect("publish recorded");
    assert_eq!(
        rec.external_effect, 0,
        "P2 records intent only, performs no effect"
    );
    assert!(
        workflow::authorize_external_action(&db, &run, "dns").is_err(),
        "publish approval must not authorize dns"
    );
}

// B1: authorize_external_action rechecks the gates at use time. A
// review fail recorded after the publish approval (same revision)
// blocks the external action and inserts no row; a fresh review pass
// (latest test still pass) unblocks it.
#[test]
fn external_action_rechecks_gates_after_approval() {
    let (_tmp, db, app, store) = fixture_app();
    let (run, rev) = gated_app_run(&db, &app, &store);
    workflow::approve(&db, &run, "publish", "operator", &rev).expect("approve publish");

    let ev = workflow::record_review_evidence(
        &db,
        &run,
        "reviewer-9",
        "fail",
        "post-approval regression found",
        &WorkflowConfig::default(),
    )
    .expect("post-approval failing review is recorded");
    assert_eq!(ev.status, "fail");
    assert_eq!(ev.revision_hash, rev);

    let err = workflow::authorize_external_action(&db, &run, "publish")
        .expect_err("failing latest review must block the external action");
    assert!(err.to_string().contains("blocked"), "{err}");
    assert!(err.to_string().contains("latest review evidence"), "{err}");
    assert!(
        db.list_external_actions(&run)
            .expect("external actions")
            .is_empty(),
        "blocked external action must insert no row"
    );

    // Re-pass: latest test evidence for the revision is still pass, so
    // a fresh review pass restores the gates and the action proceeds.
    pass_review(&db, &run);
    let rec = workflow::authorize_external_action(&db, &run, "publish").expect("publish recorded");
    assert_eq!(rec.external_effect, 0);
    assert_eq!(rec.revision_hash, rev);
    assert_eq!(
        db.list_external_actions(&run)
            .expect("external actions")
            .len(),
        1
    );
}

// B2: stage order at evidence-recording time. A review pass with no
// passing test evidence for the current revision is refused and
// inserts nothing; the same holds when the latest test evidence fails.
#[test]
fn review_pass_requires_passing_test_evidence() {
    // Arm 1: no test evidence at all for the current revision.
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let _rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    let err = workflow::record_review_evidence(
        &db,
        &run,
        "reviewer-9",
        "pass",
        "looks fine",
        &WorkflowConfig::default(),
    )
    .expect_err("review pass before any test must be refused");
    assert!(err.to_string().contains("review pass refused"), "{err}");
    assert!(err.to_string().contains("no test evidence"), "{err}");
    assert!(
        db.list_workflow_evidence(&run)
            .expect("evidence")
            .is_empty(),
        "refused review pass must insert no evidence row"
    );
    let run_row = workflow::get_run(&db, &run).expect("run");
    assert_eq!(run_row.status, "running");
    assert_eq!(run_row.current_stage, "test");
    let stages = db.list_workflow_stages(&run).expect("stages");
    let stage_status = |key: &str| {
        stages
            .iter()
            .find(|s| s.stage_key == key)
            .map(|s| s.status.as_str())
            .expect("stage exists")
    };
    assert_eq!(stage_status("test"), "running");
    assert_eq!(stage_status("review"), "pending");
    assert_eq!(stage_status("approve"), "pending");

    // Positive control: pass the test, then the review pass is accepted.
    pass_test(&db, &run, &app, &store);
    pass_review(&db, &run);

    // Arm 2: latest test evidence is fail for the current revision.
    let (_tmp2, db2, app2, store2) = fixture_app();
    let run2 = workflow::create_run(&db2, "app", "pilot", "builder-1").expect("create");
    workflow::snapshot_artifact(&db2, &run2, &app2, &store2).expect("snapshot");
    let failed = workflow::run_test_evidence(
        &db2,
        &run2,
        "exit 1",
        &app2,
        &store2.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("failing test recorded");
    assert_eq!(failed.status, "fail");
    let err = workflow::record_review_evidence(
        &db2,
        &run2,
        "reviewer-9",
        "pass",
        "looks fine",
        &WorkflowConfig::default(),
    )
    .expect_err("review pass after failed test must be refused");
    assert!(err.to_string().contains("review pass refused"), "{err}");
    assert!(err.to_string().contains("latest test evidence"), "{err}");
    assert!(err.to_string().contains("is fail"), "{err}");
    let evidence = db2.list_workflow_evidence(&run2).expect("evidence");
    assert_eq!(evidence.len(), 1, "only the failed test row may exist");
    assert_eq!(evidence[0].kind, "test");
    assert_eq!(evidence[0].status, "fail");
}

// B2: test evidence is refused outside the test/rework-build stages
// and in terminal states, inserting no evidence rows.
#[test]
fn evidence_refused_outside_test_stage_and_terminal() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    pass_test(&db, &run, &app, &store);
    assert_eq!(
        workflow::get_run(&db, &run).expect("run").current_stage,
        "review"
    );

    // In the review stage a fresh test run is refused (no row, no log run).
    let err = workflow::run_test_evidence(
        &db,
        &run,
        "true",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect_err("test evidence in review stage must be refused");
    assert!(err.to_string().contains("test evidence refused"), "{err}");
    assert_eq!(db.list_workflow_evidence(&run).expect("evidence").len(), 1);

    // In awaiting_approval a fresh test run is likewise refused.
    pass_review(&db, &run);
    let err = workflow::run_test_evidence(
        &db,
        &run,
        "true",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect_err("test evidence in approve stage must be refused");
    assert!(err.to_string().contains("test evidence refused"), "{err}");
    assert_eq!(db.list_workflow_evidence(&run).expect("evidence").len(), 2);

    // Once deployed (terminal), both evidence kinds are refused.
    workflow::approve(&db, &run, "staging_deploy", "operator", &rev).expect("approve");
    workflow::promote_to_staging(&db, &run, &store.join("staging")).expect("promote");
    assert_eq!(
        workflow::get_run(&db, &run).expect("run").status,
        "deployed"
    );
    let err = workflow::run_test_evidence(
        &db,
        &run,
        "true",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect_err("test evidence on a deployed run must be refused");
    assert!(err.to_string().contains("terminal"), "{err}");
    let err = workflow::record_review_evidence(
        &db,
        &run,
        "reviewer-9",
        "fail",
        "too late",
        &WorkflowConfig::default(),
    )
    .expect_err("review evidence on a deployed run must be refused");
    assert!(err.to_string().contains("terminal"), "{err}");
    assert_eq!(
        db.list_workflow_evidence(&run).expect("evidence").len(),
        2,
        "terminal-state refusals must insert no evidence rows"
    );
}

// §9.2 preview arm: failed test / failed review evidence blocks the
// private preview itself (not just approve), with no preview created.
#[test]
fn failed_gates_block_private_preview() {
    fn service_run() -> (TempDir, Db, PathBuf, PathBuf, String, String) {
        let tmp = TempDir::new().expect("tempdir");
        let app = tmp.path().join("landing");
        std::fs::create_dir_all(&app).expect("landing dir");
        std::fs::write(app.join("index.html"), "<h1>client</h1>\n").expect("index");
        let db = Db::open(&tmp.path().join("data").join("ember.db")).expect("db");
        let store = tmp.path().join("data").join("workflow");
        let run =
            workflow::create_run(&db, "service", "landing page", "builder-1").expect("create");
        let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
        (tmp, db, app, store, run, rev)
    }
    let pass_checks = |db: &Db, run: &str, app: &Path, store: &Path| {
        let ev = workflow::run_test_evidence(
            db,
            run,
            "grep -q client index.html",
            app,
            &store.join("evidence"),
            &WorkflowConfig::default(),
        )
        .expect("checks");
        assert_eq!(ev.status, "pass");
    };

    // Arm 1: latest test evidence is fail -> preview blocked by test gate.
    let (_tmp, db, app, store, run, rev) = service_run();
    let failed = workflow::run_test_evidence(
        &db,
        &run,
        "exit 2",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("failing checks recorded");
    assert_eq!(failed.status, "fail");
    assert_eq!(failed.revision_hash, rev);
    let preview_root = store.join("previews");
    let err = workflow::create_private_preview(&db, &run, &preview_root)
        .expect_err("failed test must block private preview");
    assert!(err.to_string().contains("latest test evidence"), "{err}");
    assert!(
        !preview_root.join(&run).exists(),
        "no preview may be created"
    );
    assert!(db
        .list_workflow_approvals(&run)
        .expect("approvals")
        .is_empty());

    // Arm 2: latest review evidence is fail -> preview and its approval
    // both blocked by the review gate.
    let (_tmp2, db2, app2, store2, run2, rev2) = service_run();
    pass_checks(&db2, &run2, &app2, &store2);
    let failed_review = workflow::record_review_evidence(
        &db2,
        &run2,
        "reviewer-9",
        "fail",
        "copy not approved",
        &WorkflowConfig::default(),
    )
    .expect("failing review recorded");
    assert_eq!(failed_review.status, "fail");
    assert_eq!(failed_review.revision_hash, rev2);
    let preview_root2 = store2.join("previews");
    let err = workflow::create_private_preview(&db2, &run2, &preview_root2)
        .expect_err("failed review must block private preview");
    assert!(err.to_string().contains("latest review evidence"), "{err}");
    let err = workflow::approve(&db2, &run2, "private_preview", "operator", &rev2)
        .expect_err("failed review must block preview approval");
    assert!(err.to_string().contains("latest review evidence"), "{err}");
    assert!(
        !preview_root2.join(&run2).exists(),
        "no preview may be created"
    );
    assert!(db2
        .list_workflow_approvals(&run2)
        .expect("approvals")
        .is_empty());
}

#[test]
fn bounded_rework_escalates_after_cap() {
    let (_tmp, db, app, store) = fixture_app();
    let cfg = WorkflowConfig {
        max_rework_attempts: 2,
    };
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    for _ in 0..3 {
        let ev =
            workflow::run_test_evidence(&db, &run, "exit 1", &app, &store.join("evidence"), &cfg)
                .expect("recorded failure");
        assert_eq!(ev.status, "fail");
    }
    let run_row = workflow::get_run(&db, &run).expect("run");
    assert_eq!(run_row.status, "escalated");
    assert_eq!(run_row.current_stage, "operator");
    assert_eq!(run_row.rework_attempts, 3);
    assert!(
        workflow::approve(&db, &run, "staging_deploy", "operator", &rev).is_err(),
        "escalated run must not approve"
    );
    assert!(
        workflow::run_test_evidence(&db, &run, "true", &app, &store.join("evidence"), &cfg)
            .is_err(),
        "escalated run must not silently continue"
    );
}

#[test]
fn self_review_and_symlink_rejected() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    let err = workflow::record_review_evidence(
        &db,
        &run,
        "builder-1",
        "pass",
        "self review",
        &WorkflowConfig::default(),
    )
    .expect_err("self-review must be rejected");
    assert!(err.to_string().contains("independent review"), "{err}");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(app.join("app.txt"), app.join("link.txt")).expect("symlink");
        let err = workflow::compute_manifest(&app).expect_err("symlink must be rejected");
        assert!(err.to_string().contains("symlink"), "{err}");
    }
}

// Binary-level pilot: the compiled `ember workflow` CLI runs the whole
// gate on a disposable app (exit evidence 1 at process level).
#[test]
fn binary_cli_pilot_end_to_end() {
    let tmp = TempDir::new().expect("tempdir");
    let app = tmp.path().join("pilot-app");
    std::fs::create_dir_all(&app).expect("app");
    std::fs::write(app.join("app.txt"), "binary pilot\n").expect("app.txt");
    std::fs::write(app.join("test.sh"), "cat app.txt\n").expect("test.sh");
    let data = tmp.path().join("data");

    let run_cli = |args: &[&str]| -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_ember"))
            .args(args)
            .env("EMBER_DATA_DIR", &data)
            .env_remove("EMBER_DB")
            .env_remove("OPENROUTER_API_KEY")
            .output()
            .expect("run ember");
        assert!(String::from_utf8_lossy(&out.stderr).contains("deprecated"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("deprecated"));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    };

    let (ok, out) = run_cli(&[
        "workflow",
        "create",
        "--kind",
        "app",
        "--title",
        "binary pilot",
        "--created-by",
        "builder-1",
    ]);
    assert!(ok, "{out}");
    let run_id = out
        .split("run=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("run id")
        .to_string();

    let (ok, out) = run_cli(&[
        "workflow",
        "snapshot",
        "--run",
        &run_id,
        "--source",
        app.to_str().expect("utf8 app path"),
    ]);
    assert!(ok, "{out}");
    let rev = out
        .split("revision=")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("revision")
        .to_string();

    for args in [
        vec![
            "workflow",
            "test",
            "--run",
            &run_id,
            "--command",
            "sh test.sh",
        ],
        vec![
            "workflow",
            "review",
            "--run",
            &run_id,
            "--reviewer",
            "reviewer-9",
            "--verdict",
            "pass",
            "--summary",
            "ok",
        ],
        vec![
            "workflow",
            "approve",
            "--run",
            &run_id,
            "--action",
            "staging_deploy",
            "--revision",
            &rev,
            "--approver",
            "operator",
        ],
        vec!["workflow", "promote", "--run", &run_id],
        vec!["workflow", "verify-staging", "--run", &run_id],
    ] {
        let (ok, out) = run_cli(&args);
        assert!(ok, "{args:?} -> {out}");
    }

    let staged = data
        .join("workflow")
        .join("staging")
        .join(&run_id)
        .join("app.txt");
    assert_eq!(
        std::fs::read_to_string(staged).expect("staged"),
        "binary pilot\n"
    );
    let (ok, out) = run_cli(&["workflow", "status", "--run", &run_id]);
    assert!(ok, "{out}");
    assert!(out.contains(&format!("artifact_revision={rev}")), "{out}");
    assert!(out.contains("status=deployed"), "{out}");
    let db = Db::open(&data.join("ember.db")).unwrap();
    let events = db.list_events(Some(&run_id), 100).unwrap();
    let mut verbs = Vec::new();
    for e in events.iter().filter(|e| e.kind == "user.command") {
        assert_eq!(e.status, "done");
        let value: serde_json::Value = serde_json::from_str(&e.payload_json).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 1);
        verbs.push(value["legacy_workflow"].as_str().unwrap().to_owned());
    }
    verbs.sort();
    assert_eq!(
        verbs,
        [
            "approve",
            "create",
            "promote",
            "review",
            "snapshot",
            "status",
            "test",
            "verify-staging"
        ]
    );
}

/// Restores process env vars on drop so env-mutating tests below cannot
/// leak settings into (or read stale ones from) a sibling test.
struct EnvRestore(Vec<(&'static str, Option<String>)>);

impl EnvRestore {
    fn capture(names: &[&'static str]) -> Self {
        Self(names.iter().map(|n| (*n, std::env::var(n).ok())).collect())
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (name, value) in &self.0 {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn run_log(ev: &ember::store::WorkflowEvidenceRecord) -> String {
    let path = ev.log_path.as_ref().expect("log path recorded");
    std::fs::read_to_string(path).expect("read evidence log")
}

// T00b A3: workflow test commands inherit only the allowlisted env:
// CARGO_HOME is absent by default and present when added to
// EMBER_SHELL_ENV_ALLOW.
#[test]
fn test_command_env_allowlist() {
    let _restore = EnvRestore::capture(&["EMBER_SHELL_ENV_ALLOW", "CARGO_HOME"]);
    std::env::set_var("CARGO_HOME", "/q6/real-cargo-home");
    std::env::remove_var("EMBER_SHELL_ENV_ALLOW");

    let echo_cargo_home = "printf '%s' \"$CARGO_HOME\"";

    // Default allowlist: CARGO_HOME is dropped, so the command sees "".
    {
        let (_tmp, db, app, store) = fixture_app();
        let run = workflow::create_run(&db, "app", "env default", "builder-1").expect("create");
        workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
        let ev = workflow::run_test_evidence(
            &db,
            &run,
            echo_cargo_home,
            &app,
            &store.join("evidence"),
            &WorkflowConfig::default(),
        )
        .expect("default-env test evidence");
        assert_eq!(ev.status, "pass", "log: {}", run_log(&ev));
        let log = run_log(&ev);
        assert!(
            !log.contains("/q6/real-cargo-home"),
            "CARGO_HOME must not leak into the default env: {log:?}"
        );
    }

    // Extended allowlist: the exact name is inherited.
    {
        std::env::set_var("EMBER_SHELL_ENV_ALLOW", "CARGO_HOME");
        let (_tmp, db, app, store) = fixture_app();
        let run = workflow::create_run(&db, "app", "env extended", "builder-1").expect("create");
        workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
        let ev = workflow::run_test_evidence(
            &db,
            &run,
            echo_cargo_home,
            &app,
            &store.join("evidence"),
            &WorkflowConfig::default(),
        )
        .expect("extended-env test evidence");
        assert_eq!(ev.status, "pass", "log: {}", run_log(&ev));
        assert!(
            run_log(&ev).contains("/q6/real-cargo-home"),
            "allowlisted CARGO_HOME must be inherited: {:?}",
            run_log(&ev)
        );
    }
}

// T00b A4: `sleep 30` under a 1s deadline fails fast with exit -1 and a
// "timed out after Ns" log line instead of blocking the workflow.
#[test]
fn test_command_timeout_kills_group_and_records_failure() {
    let _restore = EnvRestore::capture(&["EMBER_WORKFLOW_TEST_TIMEOUT_SECS"]);
    std::env::set_var("EMBER_WORKFLOW_TEST_TIMEOUT_SECS", "1");

    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "timeout", "builder-1").expect("create");
    workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
    let started = Instant::now();
    let ev = workflow::run_test_evidence(
        &db,
        &run,
        "sleep 30",
        &app,
        &store.join("evidence"),
        &WorkflowConfig::default(),
    )
    .expect("timed-out test evidence is recorded, not an error");
    let elapsed = started.elapsed();
    assert_eq!(ev.status, "fail");
    assert_eq!(ev.exit_code, Some(-1));
    assert!(
        elapsed < Duration::from_secs(15),
        "timeout not enforced (took {elapsed:?})"
    );
    let log = run_log(&ev);
    assert!(
        log.contains("timed out after 1s"),
        "timeout line missing from log: {log:?}"
    );
}

#[cfg(unix)]
#[test]
fn noisy_workflow_keeps_complete_ordered_log_and_revision_hash() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "noisy output", "builder-1").unwrap();
    let revision = workflow::snapshot_artifact(&db, &run, &app, &store).unwrap();
    let log_root = store.join("evidence");
    let ev = workflow::run_test_evidence(
        &db,
        &run,
        "head -c 1048576 /dev/zero & { head -c 1048576 /dev/zero; printf tail; } >&2 & wait",
        &app,
        &log_root,
        &WorkflowConfig::default(),
    )
    .unwrap();

    let mut expected = vec![0; 1048576];
    expected.extend_from_slice(b"\n--- stderr ---\n");
    expected.extend_from_slice(&vec![0; 1048576]);
    expected.extend_from_slice(b"tail");
    assert_eq!(std::fs::read(ev.log_path.unwrap()).unwrap(), expected);
    assert_eq!(ev.log_hash.unwrap(), workflow::sha256_hex(&expected));
    assert_eq!(ev.revision_hash, revision);
    assert_eq!(ev.status, "pass");
    assert_eq!(std::fs::read_dir(log_root.join(run)).unwrap().count(), 1);
}

#[test]
fn failed_capture_removes_spool_and_leaves_no_evidence() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "spawn error", "builder-1").unwrap();
    workflow::snapshot_artifact(&db, &run, &app, &store).unwrap();
    let log_root = store.join("evidence");
    let result = workflow::run_test_evidence(
        &db,
        &run,
        "exit 0",
        &app.join("does-not-exist"),
        &log_root,
        &WorkflowConfig::default(),
    );
    assert!(
        matches!(
            result,
            Err(workflow::WorkflowError::Io {
                operation: "capture evidence log",
                kind: "not found",
            })
        ),
        "{result:?}"
    );
    assert!(db.list_workflow_evidence(&run).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(log_root.join(run)).unwrap().count(), 0);
}

#[test]
fn failed_evidence_insert_removes_published_log() {
    let (tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "evidence insert error", "builder-1").unwrap();
    workflow::snapshot_artifact(&db, &run, &app, &store).unwrap();
    let fixture_db = rusqlite::Connection::open(tmp.path().join("data/ember.db")).unwrap();
    fixture_db
        .execute_batch(
            "CREATE TRIGGER reject_evidence BEFORE INSERT ON workflow_evidence
             BEGIN SELECT RAISE(ABORT, 'fixture rejection'); END;",
        )
        .unwrap();
    let log_root = store.join("evidence");
    let result = workflow::run_test_evidence(
        &db,
        &run,
        "printf evidence",
        &app,
        &log_root,
        &WorkflowConfig::default(),
    );
    assert!(matches!(result, Err(workflow::WorkflowError::Store(_))));
    assert!(db.list_workflow_evidence(&run).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(log_root.join(run)).unwrap().count(), 0);
}
