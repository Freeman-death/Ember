//! P2 exit-evidence tests (docs/P2.md §9): e2e pilot, failure blocks,
//! revision-change invalidation, staging hash read-back, service brief
//! private preview with separate external actions, bounded rework.

use ember::config::WorkflowConfig;
use ember::store::Db;
use ember::workflow;
use std::path::{Path, PathBuf};
use std::process::Command;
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
#[test]
fn failed_test_blocks_approve_and_promote() {
    let (_tmp, db, app, store) = fixture_app();
    let run = workflow::create_run(&db, "app", "pilot", "builder-1").expect("create");
    let rev = workflow::snapshot_artifact(&db, &run, &app, &store).expect("snapshot");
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

    let err = workflow::approve(&db, &run, "staging_deploy", "operator", &rev)
        .expect_err("failed test must block approval");
    assert!(err.to_string().contains("blocked"), "{err}");
    let err = workflow::promote_to_staging(&db, &run, &store.join("staging"))
        .expect_err("failed test must block promotion");
    assert!(err.to_string().contains("blocked"), "{err}");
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
    assert!(
        workflow::promote_to_staging(&db, &run, &store.join("staging")).is_err(),
        "failed review must block promotion"
    );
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

    // The old approval names rev1 only; promotion needs approval for the
    // current revision (rev2), which does not exist.
    let err = workflow::promote_to_staging(&db, &run, &store.join("staging"))
        .expect_err("stale approval must not promote rev2");
    assert!(err.to_string().contains("blocked"), "{err}");
    let err = workflow::approve(&db, &run, "staging_deploy", "operator", &rev1)
        .expect_err("approving a stale revision must fail");
    assert!(err.to_string().contains("stale approval"), "{err}");

    pass_test(&db, &run, &app, &store);
    pass_review(&db, &run);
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
            .env_remove("OPENROUTER_API_KEY")
            .output()
            .expect("run ember");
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
}
