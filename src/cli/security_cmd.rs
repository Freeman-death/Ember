#[cfg(feature = "security")]
use ember::config::{resolve_data_dir, resolve_db_path};
#[cfg(feature = "security")]
use std::path::PathBuf;

#[cfg(feature = "security")]
use super::args::workflow_flag;

/// P5 security CLI (M1 only): `status` + `validate-scope`. Intercepted in
/// `main` before the agent runtime. Creates no personal state; on a scope
/// refusal it writes only a refusal record (code + time, no evidence
/// content) to the separate security database. In M1 it never opens
/// evidence bytes: `validate-scope` proves the gate and the reference to
/// the authorized path, and opens nothing.
#[cfg(feature = "security")]
pub(crate) fn run_security_cli(args: &[String]) -> i32 {
    use ember::security::{
        assert_mode_separation, load_security_settings, Clock, ExpectedScope, FixedClock,
        ScopeError, SecurityConfig, SecurityDb, SystemClock,
    };
    let cmd = match args.first() {
        Some(c) => c.as_str(),
        None => {
            eprintln!(
                "usage: ember security <status|validate-scope> [--json] [--manifest PATH --root DIR --input REL --revision REV [--owner ID --workspace-id ID] [--activity import] [--now UNIX (test-only FixedClock; requires EMBER_SECURITY_ALLOW_FIXED_CLOCK=1)]]"
            );
            return 2;
        }
    };
    let rest = &args[1..];
    let json = rest.iter().any(|a| a == "--json");
    let cfg = SecurityConfig::resolve();
    let personal_dir = resolve_data_dir();
    let personal_db = resolve_db_path(&personal_dir);
    if let Err(e) = assert_mode_separation(&personal_dir, &personal_db, &cfg) {
        eprintln!(
            "security: {} code={} next: {}",
            e,
            e.code(),
            e.next_action()
        );
        return 1;
    }
    let record_refusal =
        |err: &ScopeError, hash: Option<&str>, at: i64| match SecurityDb::open(&cfg.db_path) {
            Ok(db) => {
                if let Err(re) = db.record_refusal(err.code(), hash, at) {
                    eprintln!("security: refusal record failed: {re}");
                }
            }
            Err(re) => eprintln!("security: refusal record unavailable: {re}"),
        };
    match cmd {
        "status" => {
            let db_exists = cfg.db_path.exists();
            let settings_exists = cfg.settings_path.exists();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "mode": "security",
                        "security_data_root": cfg.data_dir.display().to_string(),
                        "security_db": cfg.db_path.display().to_string(),
                        "security_settings": cfg.settings_path.display().to_string(),
                        "db_exists": db_exists,
                        "settings_exists": settings_exists,
                        "evidence_opened": false,
                    })
                );
            } else {
                println!("mode: security");
                println!("security_data_root: {}", cfg.data_dir.display());
                println!("security_db: {}", cfg.db_path.display());
                println!("security_settings: {}", cfg.settings_path.display());
                println!("db_exists: {db_exists}");
                println!("settings_exists: {settings_exists}");
            }
            0
        }
        "validate-scope" => {
            let usage = "validate-scope requires --manifest PATH --root DIR --input REL --revision REV [--owner ID --workspace-id ID] [--now UNIX (test-only; requires EMBER_SECURITY_ALLOW_FIXED_CLOCK=1)]";
            let (manifest, root, input, revision) = {
                let m = workflow_flag(rest, "manifest");
                let r = workflow_flag(rest, "root");
                let i = workflow_flag(rest, "input");
                let rev = workflow_flag(rest, "revision");
                match (m, r, i, rev) {
                    (Some(m), Some(r), Some(i), Some(rev)) => (m, r, i, rev),
                    _ => {
                        eprintln!("security: {usage}");
                        return 2;
                    }
                }
            };
            let owner_flag = workflow_flag(rest, "owner");
            let workspace_flag = workflow_flag(rest, "workspace-id");
            let activity = workflow_flag(rest, "activity").unwrap_or_else(|| "import".into());
            let now_opt = match workflow_flag(rest, "now") {
                Some(v) => match v.parse::<i64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        eprintln!("security: --now must be unix seconds");
                        return 2;
                    }
                },
                None => None,
            };
            // `--now` selects the injectable FixedClock. In the CLI it is a
            // test/diagnostic override only — never a silent production
            // clock — so it requires an explicit env opt-in, is labeled in
            // every output, and never pollutes the audit row timestamp.
            if now_opt.is_some()
                && std::env::var("EMBER_SECURITY_ALLOW_FIXED_CLOCK")
                    .ok()
                    .as_deref()
                    != Some("1")
            {
                eprintln!(
                    "security: --now is a test-only FixedClock override; set EMBER_SECURITY_ALLOW_FIXED_CLOCK=1 to enable it"
                );
                return 2;
            }
            let clock_source = if now_opt.is_some() {
                "fixed_test_override"
            } else {
                "system"
            };
            let audit_at = SystemClock.now_unix();
            let emit_refused = |e: &ScopeError, hash: Option<&str>, vnow: i64| {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "mode": "security",
                            "result": "refused",
                            "code": e.code(),
                            "error": e.to_string(),
                            "next_action": e.next_action(),
                            "manifest_hash": hash,
                            "clock_source": clock_source,
                            "validation_now_unix": vnow,
                            "evidence_opened": false,
                        })
                    );
                } else {
                    eprintln!(
                        "security: scope refused code={} error={} next: {} clock_source={} validation_now_unix={}{}",
                        e.code(),
                        e,
                        e.next_action(),
                        clock_source,
                        vnow,
                        hash.map(|h| format!(" manifest_hash={h}"))
                            .unwrap_or_default()
                    );
                }
            };
            // Authoritative expected owner/workspace come from the
            // security-root settings file (fail closed if missing or
            // malformed). `--owner`/`--workspace-id` are optional
            // assertions only: a flag conflicting with settings refuses
            // before the manifest is read, and never overrides settings.
            let settings = match load_security_settings(&cfg.settings_path) {
                Ok(s) => s,
                Err(e) => {
                    let vnow = now_opt.unwrap_or(audit_at);
                    record_refusal(&e, None, audit_at);
                    emit_refused(&e, None, vnow);
                    return 1;
                }
            };
            for (flag_val, configured, label) in [
                (&owner_flag, &settings.owner, "owner"),
                (&workspace_flag, &settings.workspace_id, "workspace-id"),
            ] {
                if let Some(fv) = flag_val {
                    if fv != configured {
                        let e = ScopeError::Settings(format!(
                            "--{label} conflicts with configured security settings {label}"
                        ));
                        let vnow = now_opt.unwrap_or(audit_at);
                        record_refusal(&e, None, audit_at);
                        emit_refused(&e, None, vnow);
                        return 1;
                    }
                }
            }
            let root_path = PathBuf::from(&root);
            let expected = ExpectedScope {
                owner: &settings.owner,
                workspace_id: &settings.workspace_id,
                authorized_root: &root_path,
            };
            // Validate once (manifest read only), then gate activity/input
            // with a no-read opener. Evidence bytes are never opened in M1.
            let (validated, at) = {
                let clock_box: Box<dyn ember::security::Clock> = match now_opt {
                    Some(n) => Box::new(FixedClock(n)),
                    None => Box::new(SystemClock),
                };
                let a = clock_box.now_unix();
                match ember::security::load_and_validate_detailed(
                    &PathBuf::from(&manifest),
                    &expected,
                    &*clock_box,
                ) {
                    Ok(v) => {
                        let hash = v.manifest_hash().to_owned();
                        // Full gate re-check (activity/input) with no-read opener.
                        match v.with_evidence(&activity, &input, &revision, |p| p) {
                            Ok(_) => (Ok(v), a),
                            Err(e) => (
                                Err(ember::security::ScopeFailure {
                                    error: e,
                                    manifest_hash: Some(hash),
                                }),
                                a,
                            ),
                        }
                    }
                    Err(f) => (Err(f), a),
                }
            };
            match validated {
                Ok(v) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "mode": "security",
                                "result": "valid",
                                "manifest_hash": v.manifest_hash(),
                                "owner": v.owner(),
                                "workspace_id": v.workspace_id(),
                                "clock_source": clock_source,
                                "validation_now_unix": at,
                                "evidence_opened": false,
                            })
                        );
                    } else {
                        println!("mode: security");
                        println!("result: valid");
                        println!("manifest_hash: {}", v.manifest_hash());
                        println!("clock_source: {clock_source}");
                        println!("validation_now_unix: {at}");
                        println!("evidence_opened: false");
                    }
                    0
                }
                Err(f) => {
                    record_refusal(&f.error, f.manifest_hash.as_deref(), audit_at);
                    emit_refused(&f.error, f.manifest_hash.as_deref(), at);
                    1
                }
            }
        }
        other => {
            eprintln!("security: unknown command '{other}' (expected status|validate-scope)");
            2
        }
    }
}
