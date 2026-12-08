//! P5 Milestone 1 guard tests: mode separation + fail-closed scope gate.
//!
//! Every refusal case proves *zero evidence reads* with a counting opener:
//! the opener increments a counter and reads the evidence file; if the
//! gate ever regressed, the counter (and the sentinel content) would show
//! it. All fixtures are synthetic local files; no network, no evidence
//! leaves the tempdir.

use ember::security::{
    assert_mode_separation, gate_evidence_access, load_and_validate, load_security_settings,
    save_security_settings, ExpectedScope, FixedClock, SecurityConfig, SecurityDb,
    SecuritySettings,
};
use ember::store::Db;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;

const OWNER: &str = "freeman";
const WORKSPACE: &str = "sec-1";
const REVISION: &str = "rev-1";
const ISSUED: i64 = 1000;
const EXPIRES: i64 = 2000;
const NOW: i64 = 1500;
const SENTINEL: &str = "SYNTHETIC-EVIDENCE-SENTINEL";

struct Fx {
    _td: tempfile::TempDir,
    root: PathBuf,
    manifest: PathBuf,
}

fn base_manifest() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "owner": OWNER,
        "workspace_id": WORKSPACE,
        "authorized_inputs": [{"path": "snap", "revision": REVISION}],
        "permitted_activities": ["import", "triage"],
        "exclusions": ["snap/excluded.txt"],
        "issued_at": ISSUED,
        "expires_at": EXPIRES,
    })
}

/// Canonical hash exactly as the validator computes it (sorted arrays,
/// BTreeMap-sorted keys, no `manifest_hash` field).
fn canonical_hash(manifest: &serde_json::Value) -> String {
    let mut v = manifest.clone();
    let obj = v.as_object_mut().expect("object");
    obj.remove("manifest_hash");
    if let Some(arr) = obj
        .get_mut("authorized_inputs")
        .and_then(|x| x.as_array_mut())
    {
        arr.sort_by(|a, b| {
            let pa = a["path"].as_str().unwrap_or("");
            let pb = b["path"].as_str().unwrap_or("");
            pa.cmp(pb)
        });
    }
    for key in ["exclusions", "permitted_activities"] {
        if let Some(arr) = obj.get_mut(key).and_then(|x| x.as_array_mut()) {
            arr.sort_by(|a, b| a.as_str().unwrap_or("").cmp(b.as_str().unwrap_or("")));
        }
    }
    let canonical = serde_json::to_string(&v).unwrap();
    use sha2::{Digest, Sha256};
    Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fixture(mutate: impl Fn(&mut serde_json::Value)) -> Fx {
    let td = tempfile::tempdir().unwrap();
    let root = td.path().join("auth");
    std::fs::create_dir_all(root.join("snap")).unwrap();
    std::fs::write(root.join("snap/evidence.txt"), SENTINEL).unwrap();
    std::fs::write(root.join("snap/excluded.txt"), SENTINEL).unwrap();
    std::fs::write(td.path().join("outside.txt"), SENTINEL).unwrap();
    let mut manifest = base_manifest();
    mutate(&mut manifest);
    let manifest_path = td.path().join("scope.json");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
    Fx {
        _td: td,
        root,
        manifest: manifest_path,
    }
}

fn expected<'a>(fx: &'a Fx) -> ExpectedScope<'a> {
    ExpectedScope {
        owner: OWNER,
        workspace_id: WORKSPACE,
        authorized_root: &fx.root,
    }
}

/// Run the gate with a counting evidence opener. Returns (result, opens).
fn gated(
    fx: &Fx,
    activity: &str,
    rel: &str,
    revision: &str,
    now: i64,
) -> (Result<String, ember::security::ScopeError>, usize) {
    let opens = Cell::new(0usize);
    let result = gate_evidence_access(
        &fx.manifest,
        &expected(fx),
        &FixedClock(now),
        activity,
        rel,
        revision,
        |path| {
            opens.set(opens.get() + 1);
            std::fs::read_to_string(&path).unwrap()
        },
    );
    (result, opens.get())
}

fn assert_refused_no_open(
    fx: &Fx,
    activity: &str,
    rel: &str,
    revision: &str,
    now: i64,
    code: &str,
) {
    let (result, opens) = gated(fx, activity, rel, revision, now);
    let err = result.expect_err("gate must refuse");
    assert_eq!(err.code(), code, "error: {err}");
    assert_eq!(opens, 0, "evidence must never be opened on refusal");
}

#[test]
fn valid_manifest_opens_evidence_exactly_once() {
    let fx = fixture(|_| {});
    let (result, opens) = gated(&fx, "import", "snap/evidence.txt", REVISION, NOW);
    assert_eq!(result.unwrap(), SENTINEL);
    assert_eq!(opens, 1);
}

#[test]
fn missing_manifest_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    std::fs::remove_file(&fx.manifest).unwrap();
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_MANIFEST_MISSING",
    );
}

#[test]
fn malformed_manifest_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    std::fs::write(&fx.manifest, "{not json").unwrap();
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_MALFORMED",
    );
}

#[test]
fn unsupported_schema_refuses_without_opening_evidence() {
    let fx = fixture(|m| m["schema_version"] = serde_json::json!(2));
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_UNSUPPORTED_SCHEMA",
    );
}

#[test]
fn missing_field_refuses_without_opening_evidence() {
    let fx = fixture(|m| {
        m.as_object_mut().unwrap().remove("owner");
    });
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_MISSING_FIELD",
    );
}

#[test]
fn owner_mismatch_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    let opens = Cell::new(0usize);
    let err = gate_evidence_access(
        &fx.manifest,
        &ExpectedScope {
            owner: "someone-else",
            workspace_id: WORKSPACE,
            authorized_root: &fx.root,
        },
        &FixedClock(NOW),
        "import",
        "snap/evidence.txt",
        REVISION,
        |_| {
            opens.set(opens.get() + 1);
        },
    )
    .expect_err("owner mismatch must refuse");
    assert_eq!(err.code(), "SCOPE_OWNER_MISMATCH");
    assert_eq!(opens.get(), 0);
}

#[test]
fn workspace_mismatch_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    let opens = Cell::new(0usize);
    let err = gate_evidence_access(
        &fx.manifest,
        &ExpectedScope {
            owner: OWNER,
            workspace_id: "other-ws",
            authorized_root: &fx.root,
        },
        &FixedClock(NOW),
        "import",
        "snap/evidence.txt",
        REVISION,
        |_| {
            opens.set(opens.get() + 1);
        },
    )
    .expect_err("workspace mismatch must refuse");
    assert_eq!(err.code(), "SCOPE_WORKSPACE_MISMATCH");
    assert_eq!(opens.get(), 0);
}

#[test]
fn expired_and_not_yet_valid_refuse_via_injected_clock() {
    let fx = fixture(|_| {});
    // Valid one second before expiry...
    let (ok, opens) = gated(&fx, "import", "snap/evidence.txt", REVISION, EXPIRES - 1);
    assert!(ok.is_ok());
    assert_eq!(opens, 1);
    // ...expired exactly at expires_at, and not-yet-valid before issued_at.
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        EXPIRES,
        "SCOPE_EXPIRED",
    );
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        ISSUED - 1,
        "SCOPE_NOT_YET_VALID",
    );
}

#[test]
fn revision_mismatch_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        "rev-WRONG",
        NOW,
        "SCOPE_REVISION_MISMATCH",
    );
}

#[test]
fn out_of_bound_input_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    assert_refused_no_open(
        &fx,
        "import",
        "other/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_PATH_NOT_ALLOWED",
    );
}

#[test]
fn traversal_inputs_refuse_without_opening_evidence() {
    let fx = fixture(|_| {});
    for rel in ["../outside.txt", "snap/../../outside.txt", "/etc/passwd"] {
        assert_refused_no_open(&fx, "import", rel, REVISION, NOW, "SCOPE_PATH_TRAVERSAL");
    }
}

#[test]
fn excluded_input_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    assert_refused_no_open(
        &fx,
        "import",
        "snap/excluded.txt",
        REVISION,
        NOW,
        "SCOPE_EXCLUDED_PATH",
    );
}

#[test]
fn unpermitted_and_unknown_activities_refuse_without_opening() {
    let fx = fixture(|_| {});
    assert_refused_no_open(
        &fx,
        "draft",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_ACTIVITY_NOT_ALLOWED",
    );
    assert_refused_no_open(
        &fx,
        "shell",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_UNSUPPORTED_ACTIVITY",
    );
}

#[test]
fn hash_mismatch_refuses_without_opening_evidence() {
    let fx = fixture(|m| m["manifest_hash"] = serde_json::json!("0".repeat(64)));
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_HASH_MISMATCH",
    );
}

#[test]
fn correct_hash_validates_regardless_of_array_order() {
    let fx = fixture(|m| {
        let hash = canonical_hash(m);
        // Reverse array order in the file; canonical hash must still verify.
        m["permitted_activities"] = serde_json::json!(["triage", "import"]);
        m["manifest_hash"] = serde_json::json!(hash);
    });
    let validated = load_and_validate(&fx.manifest, &expected(&fx), &FixedClock(NOW)).unwrap();
    assert_eq!(validated.manifest_hash().len(), 64);
    let (result, opens) = gated(&fx, "import", "snap/evidence.txt", REVISION, NOW);
    assert!(result.is_ok());
    assert_eq!(opens, 1);
}

#[cfg(unix)]
#[test]
fn symlink_evidence_component_refuses_without_opening() {
    let fx = fixture(|m| {
        m["authorized_inputs"] = serde_json::json!([{"path": "linkdir", "revision": REVISION}]);
        m["exclusions"] = serde_json::json!([]);
    });
    std::os::unix::fs::symlink(fx.root.join("snap"), fx.root.join("linkdir")).unwrap();
    assert_refused_no_open(
        &fx,
        "import",
        "linkdir/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_SYMLINK",
    );
}

#[cfg(unix)]
#[test]
fn symlink_manifest_file_refuses() {
    let fx = fixture(|_| {});
    let link = fx.manifest.with_extension("link.json");
    std::os::unix::fs::symlink(&fx.manifest, &link).unwrap();
    let err = load_and_validate(&link, &expected(&fx), &FixedClock(NOW)).unwrap_err();
    assert_eq!(err.code(), "SCOPE_MALFORMED");
}

fn table_names(db_path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

#[test]
fn cross_mode_isolation_databases_and_settings() {
    let td = tempfile::tempdir().unwrap();
    let personal_dir = td.path().join(".ember");
    let personal_db_path = personal_dir.join("ember.db");
    let personal_db = Db::open(&personal_db_path).unwrap();
    let personal_tables_before = table_names(&personal_db_path);
    assert!(personal_tables_before.iter().any(|t| t == "threads"));
    assert!(personal_tables_before.iter().any(|t| t == "memory"));

    // Personal settings with a sentinel that security must never see.
    std::fs::create_dir_all(&personal_dir).unwrap();
    let personal_settings = personal_dir.join("settings.json");
    std::fs::write(
        &personal_settings,
        r#"{"thread_id":"PERSONAL-ONLY-SENTINEL"}"#,
    )
    .unwrap();
    let personal_settings_bytes = std::fs::read(&personal_settings).unwrap();

    // Security side: sibling root, its own DB + settings.
    let security_dir = td.path().join(".ember-security");
    let security_db_path = security_dir.join("security.db");
    let security_settings_path = security_dir.join("settings.json");
    let sec_cfg = SecurityConfig {
        data_dir: security_dir.clone(),
        db_path: security_db_path.clone(),
        settings_path: security_settings_path.clone(),
    };
    assert_mode_separation(&personal_dir, &personal_db_path, &sec_cfg).unwrap();

    save_security_settings(
        &security_settings_path,
        &SecuritySettings {
            owner: OWNER.into(),
            workspace_id: WORKSPACE.into(),
        },
    )
    .unwrap();
    let loaded = load_security_settings(&security_settings_path).unwrap();
    assert_eq!(loaded.owner, OWNER);
    assert_eq!(loaded.workspace_id, WORKSPACE);
    // Personal settings bytes untouched by security writes...
    assert_eq!(
        std::fs::read(&personal_settings).unwrap(),
        personal_settings_bytes
    );

    let sec_db = SecurityDb::open(&security_db_path).unwrap();
    sec_db.record_refusal("SCOPE_EXPIRED", None, NOW).unwrap();
    drop(sec_db);
    drop(personal_db);

    let sec_tables = table_names(&security_db_path);
    assert_eq!(sec_tables, vec!["scope_refusals", "sec_metadata"]);
    for personal_table in &personal_tables_before {
        assert!(
            !sec_tables.contains(personal_table),
            "security db must not contain personal table {personal_table}"
        );
    }
    // ...and personal tables are unchanged after all security operations.
    assert_eq!(table_names(&personal_db_path), personal_tables_before);
    assert_eq!(
        std::fs::read(&personal_settings).unwrap(),
        personal_settings_bytes
    );
}

#[test]
fn refusal_record_contains_no_evidence_content() {
    let fx = fixture(|_| {});
    let err = load_and_validate(&fx.manifest, &expected(&fx), &FixedClock(EXPIRES)).unwrap_err();
    assert_eq!(err.code(), "SCOPE_EXPIRED");
    let td = fx.root.parent().unwrap().to_path_buf();
    let sec_db_path = td.join(".ember-security/security.db");
    let db = SecurityDb::open(&sec_db_path).unwrap();
    let id = db.record_refusal(err.code(), None, EXPIRES).unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].id, id);
    assert_eq!(refusals[0].check_code, "SCOPE_EXPIRED");
    drop(db);
    // Neither the DB file nor its WAL may contain the evidence sentinel.
    for suffix in ["", "-wal"] {
        let p = PathBuf::from(format!("{}{suffix}", sec_db_path.display()));
        if p.exists() {
            let bytes = std::fs::read(&p).unwrap();
            assert!(
                !bytes
                    .windows(SENTINEL.len())
                    .any(|w| w == SENTINEL.as_bytes()),
                "refusal record must not contain evidence content"
            );
        }
    }
}

fn run_binary(home: &Path, security_dir: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("EMBER_SECURITY_DATA_DIR", security_dir)
        .env_remove("EMBER_DATA_DIR")
        .env_remove("EMBER_DB")
        .env_remove("EMBER_SECURITY_DB")
        .env_remove("XDG_DATA_HOME")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("EMBER_ENV_FILE")
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn security_cli_status_creates_no_personal_state() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.path().join(".ember-security");
    let (ok, stdout, stderr) = run_binary(&home, &security_dir, &["security", "status"]);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("mode: security"), "stdout: {stdout}");
    assert!(stdout.contains(&security_dir.display().to_string()));
    assert!(
        !home.join(".ember").exists(),
        "status must not create personal state"
    );
    assert!(
        !security_dir.join("security.db").exists(),
        "status is read-only"
    );
}

#[test]
fn security_cli_validate_scope_gates_and_records_refusal_only() {
    let fx = fixture(|_| {});
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.join(".ember-security");
    let base_args: Vec<String> = vec![
        "security".into(),
        "validate-scope".into(),
        "--manifest".into(),
        fx.manifest.display().to_string(),
        "--root".into(),
        fx.root.display().to_string(),
        "--owner".into(),
        OWNER.into(),
        "--workspace-id".into(),
        WORKSPACE.into(),
        "--input".into(),
        "snap/evidence.txt".into(),
        "--revision".into(),
        REVISION.into(),
    ];
    // Expired via injected --now: refused, recorded, personal untouched.
    let mut expired_args = base_args.clone();
    expired_args.push("--now".into());
    expired_args.push(EXPIRES.to_string());
    let refs: Vec<&str> = expired_args.iter().map(|s| s.as_str()).collect();
    let (ok, _stdout, stderr) = run_binary(&home, &security_dir, &refs);
    assert!(!ok, "expired scope must exit nonzero");
    assert!(stderr.contains("SCOPE_EXPIRED"), "stderr: {stderr}");
    let db = SecurityDb::open(&security_dir.join("security.db")).unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].check_code, "SCOPE_EXPIRED");
    drop(db);
    assert!(!home.join(".ember").exists());

    // Valid at NOW: accepted, hash reported, still no personal state.
    let mut valid_args = base_args;
    valid_args.push("--now".into());
    valid_args.push(NOW.to_string());
    let refs: Vec<&str> = valid_args.iter().map(|s| s.as_str()).collect();
    let (ok, stdout, stderr) = run_binary(&home, &security_dir, &refs);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("result: valid"), "stdout: {stdout}");
    assert!(stdout.contains("evidence_opened: false"));
    assert!(!home.join(".ember").exists());
}

#[test]
fn personal_version_smoke_unchanged() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.path().join(".ember-security");
    let (ok, stdout, stderr) = run_binary(&home, &security_dir, &["--version"]);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("ember "), "stdout: {stdout}");
    assert!(
        !security_dir.exists(),
        "--version must not touch security state"
    );
}
