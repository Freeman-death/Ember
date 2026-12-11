//! P5 Milestone 1 guard tests: mode separation + fail-closed scope gate.
//!
//! Every refusal case proves *zero evidence reads* with a counting opener:
//! the opener increments a counter and reads the evidence file; if the
//! gate ever regressed, the counter (and the sentinel content) would show
//! it. All fixtures are synthetic local files; no network, no evidence
//! leaves the tempdir.

#![cfg(feature = "security")]

use ember::security::{
    assert_mode_separation, gate_evidence_access, load_and_validate, load_and_validate_detailed,
    load_security_settings, save_security_settings, ExpectedScope, FixedClock, SecurityConfig,
    SecurityDb, SecuritySettings,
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
    // Stamp a correct required `manifest_hash` unless the mutation set one
    // explicitly (wrong-hash test). Hash is over canonical sorted contents.
    if manifest
        .as_object()
        .map(|o| !o.contains_key("manifest_hash"))
        .unwrap_or(false)
    {
        let hash = canonical_hash(&manifest);
        manifest["manifest_hash"] = serde_json::json!(hash);
    }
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
        data_dir: security_dir,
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
    // P6 M1 (schema v2, additive): security runs/provenance + catalog
    // diagnostics join the P5 tables. The isolation invariant below —
    // no personal table may appear — is unchanged.
    assert_eq!(
        sec_tables,
        vec![
            "catalog_diagnostics",
            "run_skill_provenance",
            "scope_refusals",
            "sec_metadata",
            "security_runs"
        ]
    );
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
    let failure =
        load_and_validate_detailed(&fx.manifest, &expected(&fx), &FixedClock(EXPIRES)).unwrap_err();
    assert_eq!(failure.code(), "SCOPE_EXPIRED");
    let td = fx.root.parent().unwrap().to_path_buf();
    let sec_db_path = td.join(".ember-security/security.db");
    let db = SecurityDb::open(&sec_db_path).unwrap();
    let id = db
        .record_refusal(failure.code(), failure.manifest_hash.as_deref(), EXPIRES)
        .unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].id, id);
    assert_eq!(refusals[0].check_code, "SCOPE_EXPIRED");
    assert_eq!(
        refusals[0].manifest_hash.as_deref(),
        Some(canonical_hash(&base_manifest()).as_str())
    );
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
    run_binary_env(
        home,
        home,
        args,
        &[(
            "EMBER_SECURITY_DATA_DIR",
            security_dir.to_str().expect("utf8 path"),
        )],
    )
}

/// Binary runner with explicit cwd + env overrides (relative-path and
/// personal-mode separation repros need both). All inherited Ember env is
/// scrubbed first, then `envs` applied.
fn run_binary_env(
    cwd: &Path,
    home: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
) -> (bool, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("EMBER_DATA_DIR")
        .env_remove("EMBER_DB")
        .env_remove("EMBER_SECURITY_DATA_DIR")
        .env_remove("EMBER_SECURITY_DB")
        .env_remove("EMBER_SECURITY_ALLOW_FIXED_CLOCK")
        .env_remove("XDG_DATA_HOME")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("EMBER_ENV_FILE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn seed_security_settings(security_dir: &Path, owner: &str, workspace_id: &str) {
    std::fs::create_dir_all(security_dir).unwrap();
    save_security_settings(
        &security_dir.join("settings.json"),
        &SecuritySettings {
            owner: owner.into(),
            workspace_id: workspace_id.into(),
        },
    )
    .unwrap();
}

/// `validate-scope` argv for a fixture (owner/workspace come from the
/// seeded security settings; flags are optional assertions).
fn validate_args(fx: &Fx) -> Vec<String> {
    vec![
        "security".into(),
        "validate-scope".into(),
        "--manifest".into(),
        fx.manifest.display().to_string(),
        "--root".into(),
        fx.root.display().to_string(),
        "--input".into(),
        "snap/evidence.txt".into(),
        "--revision".into(),
        REVISION.into(),
    ]
}

fn run_validate(
    home: &Path,
    security_dir: &Path,
    args: &[String],
    allow_fixed_clock: bool,
) -> (bool, String, String) {
    let sec = security_dir.to_str().expect("utf8 path");
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if allow_fixed_clock {
        run_binary_env(
            home,
            home,
            &refs,
            &[
                ("EMBER_SECURITY_DATA_DIR", sec),
                ("EMBER_SECURITY_ALLOW_FIXED_CLOCK", "1"),
            ],
        )
    } else {
        run_binary_env(home, home, &refs, &[("EMBER_SECURITY_DATA_DIR", sec)])
    }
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
    seed_security_settings(&security_dir, OWNER, WORKSPACE);
    let expected_hash = canonical_hash(&base_manifest());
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
    let (ok, _stdout, stderr) = run_binary_env(
        &home,
        &home,
        &refs,
        &[
            (
                "EMBER_SECURITY_DATA_DIR",
                security_dir.to_str().expect("utf8 path"),
            ),
            ("EMBER_SECURITY_ALLOW_FIXED_CLOCK", "1"),
        ],
    );
    assert!(!ok, "expired scope must exit nonzero");
    assert!(stderr.contains("SCOPE_EXPIRED"), "stderr: {stderr}");
    assert!(
        stderr.contains("clock_source=fixed_test_override"),
        "stderr: {stderr}"
    );
    let db = SecurityDb::open(&security_dir.join("security.db")).unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].check_code, "SCOPE_EXPIRED");
    // M2: the refusal audit row carries the computed manifest hash.
    assert_eq!(
        refusals[0].manifest_hash.as_deref(),
        Some(expected_hash.as_str())
    );
    drop(db);
    assert!(!home.join(".ember").exists());

    // Valid at NOW: accepted, hash reported, still no personal state.
    let mut valid_args = base_args;
    valid_args.push("--now".into());
    valid_args.push(NOW.to_string());
    let refs: Vec<&str> = valid_args.iter().map(|s| s.as_str()).collect();
    let (ok, stdout, stderr) = run_binary_env(
        &home,
        &home,
        &refs,
        &[
            (
                "EMBER_SECURITY_DATA_DIR",
                security_dir.to_str().expect("utf8 path"),
            ),
            ("EMBER_SECURITY_ALLOW_FIXED_CLOCK", "1"),
        ],
    );
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("result: valid"), "stdout: {stdout}");
    assert!(stdout.contains(&expected_hash), "stdout: {stdout}");
    assert!(stdout.contains("clock_source: fixed_test_override"));
    assert!(stdout.contains("evidence_opened: false"));
    assert!(!home.join(".ember").exists());
}

#[test]
fn missing_manifest_hash_refuses_without_opening_evidence() {
    let fx = fixture(|_| {});
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&fx.manifest).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("manifest_hash");
    std::fs::write(&fx.manifest, serde_json::to_string(&v).unwrap()).unwrap();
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
fn unsupported_field_and_duplicate_inputs_refuse_without_opening() {
    let fx = fixture(|m| m["bogus_field"] = serde_json::json!(1));
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_UNSUPPORTED_FIELD",
    );
    let fx = fixture(|m| {
        m["authorized_inputs"] = serde_json::json!([
            {"path": "snap", "revision": REVISION},
            {"path": "snap", "revision": REVISION},
        ]);
    });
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
fn oversize_manifest_and_excessive_ttl_refuse_without_opening() {
    let fx = fixture(|_| {});
    std::fs::write(&fx.manifest, " ".repeat(1024 * 1024 + 1)).unwrap();
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_OUT_OF_BOUNDS",
    );
    let fx = fixture(|m| m["expires_at"] = serde_json::json!(ISSUED + 367 * 24 * 3600));
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_OUT_OF_BOUNDS",
    );
    let fx = fixture(|m| m["authorized_inputs"] = serde_json::json!([]));
    assert_refused_no_open(
        &fx,
        "import",
        "snap/evidence.txt",
        REVISION,
        NOW,
        "SCOPE_OUT_OF_BOUNDS",
    );
}

#[cfg(unix)]
#[test]
fn exclusion_case_matches_filesystem_semantics() {
    // Exclusion spelled with different case than the authorized input.
    // On a case-insensitive filesystem both names are the same file and
    // the exclusion must win; on a case-sensitive one they are distinct
    // files and the canonical recheck must NOT exclude. The filesystem
    // itself decides via canonicalization — no string folding.
    let fx = fixture(|m| m["exclusions"] = serde_json::json!(["snap/Excluded.txt"]));
    std::fs::write(fx.root.join("snap/Excluded.txt"), SENTINEL).unwrap();
    let same_file = std::fs::canonicalize(fx.root.join("snap/excluded.txt")).unwrap()
        == std::fs::canonicalize(fx.root.join("snap/Excluded.txt")).unwrap();
    if same_file {
        assert_refused_no_open(
            &fx,
            "import",
            "snap/excluded.txt",
            REVISION,
            NOW,
            "SCOPE_EXCLUDED_PATH",
        );
    } else {
        let (result, opens) = gated(&fx, "import", "snap/excluded.txt", REVISION, NOW);
        assert!(result.is_ok());
        assert_eq!(opens, 1);
    }
}

#[test]
fn security_relative_root_inside_personal_refused_no_create() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    let personal = home.join(".ember");
    std::fs::create_dir_all(&personal).unwrap();
    // cwd = personal root; EMBER_SECURITY_DATA_DIR=sub resolves inside it.
    let (ok, _stdout, stderr) = run_binary_env(
        &personal,
        &home,
        &["security", "status"],
        &[("EMBER_SECURITY_DATA_DIR", "sub")],
    );
    assert!(!ok, "relative overlap must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!personal.join("sub").exists(), "nothing may be created");
    assert!(!personal.join("security.db").exists());
}

#[cfg(unix)]
#[test]
fn security_symlink_db_into_personal_refused_no_create() {
    let fx = fixture(|_| {});
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    let personal = home.join(".ember");
    std::fs::create_dir_all(&personal).unwrap();
    let personal_db = personal.join("ember.db");
    std::fs::write(&personal_db, b"PERSONAL-DB-SENTINEL").unwrap();
    let link_db = home.join("sec-link.db");
    std::os::unix::fs::symlink(&personal_db, &link_db).unwrap();
    let security_dir = home.join(".ember-security");
    seed_security_settings(&security_dir, OWNER, WORKSPACE);
    let mut args = validate_args(&fx);
    args.push("--now".into());
    args.push(NOW.to_string());
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let (ok, _stdout, stderr) = run_binary_env(
        &home,
        &home,
        &refs,
        &[
            ("EMBER_SECURITY_DATA_DIR", security_dir.to_str().unwrap()),
            ("EMBER_SECURITY_DB", link_db.to_str().unwrap()),
            ("EMBER_SECURITY_ALLOW_FIXED_CLOCK", "1"),
        ],
    );
    assert!(!ok, "symlinked DB into personal must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert_eq!(
        std::fs::read(&personal_db).unwrap(),
        b"PERSONAL-DB-SENTINEL"
    );
    assert!(!security_dir.join("security.db").exists());
}

#[test]
fn personal_entrypoints_into_security_root_refused_no_create() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let sec = home.join(".ember-security");
    let (ok, _stdout, stderr) = run_binary_env(
        &home,
        &home,
        &["--doctor"],
        &[
            ("EMBER_DATA_DIR", sec.to_str().unwrap()),
            ("EMBER_DB", sec.join("security.db").to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "personal doctor into security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!sec.exists(), "--doctor must not create security root");
    // Relative personal spelling resolves to the same refusal.
    let (ok, _stdout, stderr) = run_binary_env(
        &home,
        &home,
        &["--doctor"],
        &[
            ("EMBER_DATA_DIR", ".ember-security"),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok);
    assert!(stderr.contains("MODE_SEPARATION_VIOLATED"));
    assert!(!sec.exists());
    // Workflow entrypoint is guarded too (it bypasses build_config).
    let (ok, _stdout, stderr) = run_binary_env(
        &home,
        &home,
        &["workflow", "status"],
        &[
            ("EMBER_DATA_DIR", sec.to_str().unwrap()),
            ("EMBER_DB", sec.join("security.db").to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "workflow into security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!sec.exists(), "workflow must create nothing");
}

#[test]
fn security_cli_missing_settings_refuses_closed() {
    let fx = fixture(|_| {});
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.join(".ember-security");
    // No settings.json seeded: fail closed before manifest validation.
    let mut args = validate_args(&fx);
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, _stdout, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(!ok);
    assert!(
        stderr.contains("SECURITY_SETTINGS_ERROR"),
        "stderr: {stderr}"
    );
    let db = SecurityDb::open(&security_dir.join("security.db")).unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].check_code, "SECURITY_SETTINGS_ERROR");
    assert_eq!(refusals[0].manifest_hash, None);
    assert!(!home.join(".ember").exists());
}

#[test]
fn security_cli_settings_owner_is_authoritative() {
    // Settings say alice; manifest says freeman; no owner flags.
    // Manifest must mismatch against settings (not the other way round).
    let fx = fixture(|_| {});
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.join(".ember-security");
    seed_security_settings(&security_dir, "alice", WORKSPACE);
    let mut args = validate_args(&fx);
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, _s, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(!ok);
    assert!(stderr.contains("SCOPE_OWNER_MISMATCH"), "stderr: {stderr}");
    let db = SecurityDb::open(&security_dir.join("security.db")).unwrap();
    let refusals = db.refusals().unwrap();
    assert_eq!(refusals[0].check_code, "SCOPE_OWNER_MISMATCH");
    assert_eq!(
        refusals[0].manifest_hash.as_deref(),
        Some(canonical_hash(&base_manifest()).as_str())
    );
    drop(db);

    // Manifest says alice, but --owner mallory conflicts with settings:
    // refused as a settings conflict before the manifest can pass.
    let fx = fixture(|m| m["owner"] = serde_json::json!("alice"));
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.join(".ember-security");
    seed_security_settings(&security_dir, "alice", WORKSPACE);
    let mut args = validate_args(&fx);
    args.push("--owner".into());
    args.push("mallory".into());
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, _s, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(!ok);
    assert!(
        stderr.contains("SECURITY_SETTINGS_ERROR"),
        "stderr: {stderr}"
    );

    // Manifest alice + no flags: settings alone authorize -> valid.
    let mut args = validate_args(&fx);
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, stdout, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("result: valid"), "stdout: {stdout}");
}

#[test]
fn security_cli_now_requires_opt_in_and_json_shapes() {
    let fx = fixture(|_| {});
    let td = fx.root.parent().unwrap().to_path_buf();
    let home = td.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let security_dir = td.join(".ember-security");
    seed_security_settings(&security_dir, OWNER, WORKSPACE);
    let expected_hash = canonical_hash(&base_manifest());

    // --now without the opt-in env is a usage refusal.
    let mut args = validate_args(&fx);
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, _s, stderr) = run_validate(&home, &security_dir, &args, false);
    assert!(!ok);
    assert!(
        stderr.contains("EMBER_SECURITY_ALLOW_FIXED_CLOCK"),
        "stderr: {stderr}"
    );

    // JSON valid at NOW with the opt-in.
    let mut args = validate_args(&fx);
    args.push("--json".into());
    args.push("--now".into());
    args.push(NOW.to_string());
    let (ok, stdout, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(ok, "stderr: {stderr}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["result"], "valid");
    assert_eq!(v["manifest_hash"], expected_hash);
    assert_eq!(v["clock_source"], "fixed_test_override");
    assert_eq!(v["evidence_opened"], false);

    // JSON refused when expired carries code + computed hash.
    let mut args = validate_args(&fx);
    args.push("--json".into());
    args.push("--now".into());
    args.push(EXPIRES.to_string());
    let (ok, stdout, stderr) = run_validate(&home, &security_dir, &args, true);
    assert!(!ok, "stderr: {stderr}");
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(v["result"], "refused");
    assert_eq!(v["code"], "SCOPE_EXPIRED");
    assert_eq!(v["manifest_hash"], expected_hash);

    // Unknown security command is a usage error.
    let (ok, _s, stderr) = run_binary(&home, &security_dir, &["security", "bogus"]);
    assert!(!ok);
    assert!(stderr.contains("unknown command"), "stderr: {stderr}");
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

/// Round-2 residual (canonicalizer re-entry): a missing component followed
/// by `..` and a symlink back into the other mode's tree must still resolve
/// physically and refuse, creating nothing — in both directions.
#[cfg(unix)]
#[test]
fn missing_component_dotdot_reentry_refused_no_create() {
    let td = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(td.path()).unwrap();
    let home = base.join("home");
    let personal = home.join(".ember");
    std::fs::create_dir_all(&personal).unwrap();
    let link_p = home.join("linkP");
    std::os::unix::fs::symlink(&personal, &link_p).unwrap();
    // Security side: $H/missing/../linkP/sec is physically $P/sec.
    let sec_spelling = home.join("missing/../linkP/sec");
    let (ok, _s, stderr) = run_binary_env(
        &home,
        &home,
        &["security", "status"],
        &[
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec_spelling.to_str().unwrap()),
        ],
    );
    assert!(!ok, "re-entry security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!personal.join("sec").exists());
    assert!(!home.join("missing").exists());
    // Personal side: EMBER_DB=$H/missingW/../linkS/security.db is
    // physically inside the security root (round-1 B2 repro, new spelling).
    let sec = home.join(".ember-security");
    std::fs::create_dir_all(&sec).unwrap();
    let link_s = home.join("linkS");
    std::os::unix::fs::symlink(&sec, &link_s).unwrap();
    let db_spelling = home.join("missingW/../linkS/security.db");
    let (ok, _s, stderr) = run_binary_env(
        &home,
        &home,
        &["--doctor"],
        &[
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_DB", db_spelling.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "re-entry personal DB into security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!sec.join("security.db").exists());
    assert!(!home.join("missingW").exists());
}

#[test]
fn job_worker_into_security_root_refused_no_create() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let personal = home.join(".ember");
    std::fs::create_dir_all(&personal).unwrap();
    let sec = home.join(".ember-security");
    let sec_db = sec.join("security.db");
    let (ok, _s, stderr) = run_binary_env(
        &home,
        &home,
        &[
            "__job-worker",
            "--db",
            sec_db.to_str().unwrap(),
            "--thread-id",
            "t1",
            "--job-id",
            "j1",
        ],
        &[
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "job-worker into security DB must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!sec.exists(), "__job-worker must not create security root");
}

fn run_ingress(home: &Path, args: &[&str], envs: &[(&str, &str)]) -> (bool, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember-ingress"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home)
        .env_remove("EMBER_DATA_DIR")
        .env_remove("EMBER_DB")
        .env_remove("EMBER_SECURITY_DATA_DIR")
        .env_remove("EMBER_SECURITY_DB")
        .env_remove("EMBER_INGRESS_DB")
        .env_remove("EMBER_INGRESS_TOKEN");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn ingress_serve_and_backup_restore_refuse_security_paths() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let personal = home.join(".ember");
    std::fs::create_dir_all(&personal).unwrap();
    let sec = home.join(".ember-security");
    // Serve path: ledger DB inside the security root refuses pre-open.
    let (ok, _s, stderr) = run_ingress(
        &home,
        &[],
        &[
            ("EMBER_INGRESS_TOKEN", "0123456789abcdef"),
            ("EMBER_INGRESS_DB", sec.join("ingress.db").to_str().unwrap()),
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "ingress serve into security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!sec.join("ingress.db").exists());
    // Backup/restore operands inside the security root refuse pre-op.
    let seed = personal.join("seed.db");
    std::fs::write(&seed, b"PERSONAL-SEED").unwrap();
    let dst = sec.join("security.db");
    let (ok, _s, stderr) = run_ingress(
        &home,
        &["--restore", seed.to_str().unwrap(), dst.to_str().unwrap()],
        &[
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "ingress --restore into security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!dst.exists());
    let copy = personal.join("copy.db");
    let (ok, _s, stderr) = run_ingress(
        &home,
        &["--backup", dst.to_str().unwrap(), copy.to_str().unwrap()],
        &[
            ("EMBER_DATA_DIR", personal.to_str().unwrap()),
            ("EMBER_SECURITY_DATA_DIR", sec.to_str().unwrap()),
        ],
    );
    assert!(!ok, "ingress --backup from security root must refuse");
    assert!(
        stderr.contains("MODE_SEPARATION_VIOLATED"),
        "stderr: {stderr}"
    );
    assert!(!copy.exists());
}
