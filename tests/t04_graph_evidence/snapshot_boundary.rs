use super::*;

async fn settle(root: &Path, spec: Value, data: &Path) -> Option<graph::Artifact> {
    let db = begin(
        root,
        json!({"snapshot":spec}),
        json!({"command":"true"}),
        json!({"prompt":"Approve?"}),
    )
    .with_command_workspace(&root.join("src"), data)
    .unwrap();
    execute(&db, START).await;
    db.apply_workflow_event(last(&db).id, 10).unwrap();
    graph::current_artifact(&db, KEY.run_id).unwrap()
}

#[tokio::test]
async fn snapshot_rejects_source_below_data_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let data = root.join("src/data");
    fs::create_dir_all(data.join("runs")).unwrap();
    fs::write(data.join("runs/log"), "secret").unwrap();
    assert!(settle(root, json!({"source":"data/runs"}), &data)
        .await
        .is_none());
}

#[tokio::test]
async fn git_snapshot_rejects_external_common_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = project(root);
    let external = root.join("external");
    fs::create_dir(&external).unwrap();
    git(&external, &["init"]);
    git(&external, &["commit", "--allow-empty", "-m", "initial"]);
    fs::create_dir(source.join(".git")).unwrap();
    fs::copy(external.join(".git/HEAD"), source.join(".git/HEAD")).unwrap();
    fs::write(
        source.join(".git/commondir"),
        external.join(".git").to_str().unwrap(),
    )
    .unwrap();
    assert!(settle(root, json!({"source":"project","kind":"git"}), root)
        .await
        .is_none());
}

#[tokio::test]
async fn git_snapshot_resolves_packed_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = project(root);
    git(&source, &["init"]);
    git(&source, &["commit", "--allow-empty", "-m", "initial"]);
    git(&source, &["pack-refs", "--all"]);
    let commit = git(&source, &["rev-parse", "HEAD"]);
    let artifact = settle(root, json!({"source":"project","kind":"git"}), root)
        .await
        .unwrap();
    assert!(artifact
        .revision
        .hash
        .starts_with(&format!("git:{commit}:")));
}

#[cfg(unix)]
#[tokio::test]
async fn git_snapshot_rejects_redirected_metadata() {
    for name in ["HEAD", "objects", "refs", "refs/heads"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let source = project(root);
        git(&source, &["init"]);
        git(&source, &["commit", "--allow-empty", "-m", "initial"]);
        let item = source.join(".git").join(name);
        let outside = root.join("outside");
        fs::rename(&item, &outside).unwrap();
        std::os::unix::fs::symlink(outside, item).unwrap();
        assert!(settle(root, json!({"source":"project","kind":"git"}), root)
            .await
            .is_none());
    }
}

#[tokio::test]
async fn omitted_kind_detects_repository_at_source_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = project(root);
    git(&source, &["init"]);
    git(&source, &["commit", "--allow-empty", "-m", "initial"]);
    let commit = git(&source, &["rev-parse", "HEAD"]);
    let artifact = settle(root, json!({"source":"project"}), root)
        .await
        .unwrap();
    assert!(artifact
        .revision
        .hash
        .starts_with(&format!("git:{commit}:")));
    assert!(!artifact.snapshot.join(".git").exists());
}

#[tokio::test]
async fn explicit_dir_snapshot_uses_plain_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = project(root);
    let artifact = settle(root, json!({"source":"project","kind":"dir"}), root)
        .await
        .unwrap();
    assert_eq!(
        artifact.revision.hash,
        ember::workflow::revision_hash(&ember::workflow::compute_manifest(&source).unwrap())
    );
}

#[tokio::test]
async fn explicit_dir_overrides_git_detection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = project(root);
    git(&source, &["init"]);
    let artifact = settle(root, json!({"source":"project","kind":"dir"}), root)
        .await
        .unwrap();
    assert!(artifact.snapshot.join(".git/HEAD").is_file());
    assert_eq!(
        artifact.revision.hash,
        ember::workflow::revision_hash(&ember::workflow::compute_manifest(&source).unwrap())
    );
}
