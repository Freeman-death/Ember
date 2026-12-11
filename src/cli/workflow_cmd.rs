use ember::config::{resolve_data_dir, resolve_db_path, WorkflowConfig};
use ember::store::Db;
use ember::workflow as ember_workflow;
use std::path::PathBuf;

use super::args::workflow_flag;

fn dispatch_workflow_cmd(
    cmd: &str,
    rest: &[String],
    db: &Db,
    run_id: &str,
    root: &std::path::Path,
    cfg: &WorkflowConfig,
) -> Result<String, String> {
    match cmd {
        "create" => {
            let kind = workflow_flag(rest, "kind").ok_or("create requires --kind app|service")?;
            let title = workflow_flag(rest, "title").unwrap_or_default();
            let created_by = workflow_flag(rest, "created-by").unwrap_or_else(|| "operator".into());
            let id = ember_workflow::create_run(db, &kind, &title, &created_by)
                .map_err(|e| e.to_string())?;
            Ok(format!("run={id} kind={kind}"))
        }
        "snapshot" => {
            let source = workflow_flag(rest, "source").ok_or("snapshot requires --source DIR")?;
            let rev = ember_workflow::snapshot_artifact(db, run_id, &PathBuf::from(&source), root)
                .map_err(|e| e.to_string())?;
            Ok(format!("run={run_id} revision={rev}"))
        }
        "test" => run_workflow_test_cmd(rest, db, run_id, root, cfg),
        "review" => {
            let reviewer =
                workflow_flag(rest, "reviewer").ok_or("review requires --reviewer ID")?;
            let verdict = workflow_flag(rest, "verdict").unwrap_or_else(|| "pass".into());
            let summary = workflow_flag(rest, "summary").unwrap_or_default();
            let ev = ember_workflow::record_review_evidence(
                db, run_id, &reviewer, &verdict, &summary, cfg,
            )
            .map_err(|e| e.to_string())?;
            Ok(format!("evidence={} verdict={verdict}", ev.id))
        }
        "approve" => {
            let action = workflow_flag(rest, "action").ok_or("approve requires --action")?;
            let revision =
                workflow_flag(rest, "revision").ok_or("approve requires --revision HASH")?;
            let approver = workflow_flag(rest, "approver").unwrap_or_else(|| "operator".into());
            let id = ember_workflow::approve(db, run_id, &action, &approver, &revision)
                .map_err(|e| e.to_string())?;
            Ok(format!("approval={id} action={action} revision={revision}"))
        }
        "promote" => {
            let dep = ember_workflow::promote_to_staging(db, run_id, &root.join("staging"))
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "staging deployment={} env={} revision={} verified={} path={}",
                dep.id,
                dep.environment,
                dep.revision_hash,
                dep.verified_hash.as_deref().unwrap_or("none"),
                dep.staging_path
            ))
        }
        "preview" => {
            let dest = ember_workflow::create_private_preview(db, run_id, &root.join("previews"))
                .map_err(|e| e.to_string())?;
            Ok(format!("private preview path={}", dest.display()))
        }
        "external" => {
            let action = workflow_flag(rest, "action")
                .ok_or("external requires --action send|publish|dns")?;
            let rec = ember_workflow::authorize_external_action(db, run_id, &action)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "external action={} id={} external_effect={} (recorded only, no effect performed)",
                rec.action, rec.id, rec.external_effect
            ))
        }
        "verify-staging" => {
            let verified = ember_workflow::verify_staging(db, run_id, &root.join("staging"))
                .map_err(|e| e.to_string())?;
            Ok(format!("staging verified revision={verified}"))
        }
        "status" => ember_workflow::status_summary(db, run_id).map_err(|e| e.to_string()),
        other => Err(format!("unknown workflow command '{other}'")),
    }
}

fn run_workflow_test_cmd(
    rest: &[String],
    db: &Db,
    run_id: &str,
    root: &std::path::Path,
    cfg: &WorkflowConfig,
) -> Result<String, String> {
    let command = workflow_flag(rest, "command").ok_or("test requires --command CMD")?;
    let run = ember_workflow::get_run(db, run_id).map_err(|e| e.to_string())?;
    let work = workflow_flag(rest, "workdir")
        .or_else(|| run.artifact_source.clone())
        .unwrap_or_else(|| ".".into());
    let ev = ember_workflow::run_test_evidence(
        db,
        run_id,
        &command,
        &PathBuf::from(&work),
        &root.join("evidence"),
        cfg,
    )
    .map_err(|e| e.to_string())?;
    if ev.status != "pass" {
        return Err(format!(
            "evidence={} status=fail exit={} command={command}",
            ev.id,
            ev.exit_code.unwrap_or(-1)
        ));
    }
    Ok(format!(
        "evidence={} status={} exit={} command={command}",
        ev.id,
        ev.status,
        ev.exit_code.unwrap_or(-1)
    ))
}

/// P2 workflow CLI: DB/filesystem only, no agent runtime. Intercepted in
/// `main` like `__job-worker` so a bare `workflow` token never collides
/// with `--once` prompt parsing.
pub(crate) fn run_workflow_cli(args: &[String]) -> i32 {
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: ember workflow <create|snapshot|test|review|approve|promote|preview|external|status|verify-staging> [--run ID] ..."
        );
        return 2;
    };
    let rest = &args[1..];
    let data_dir = resolve_data_dir();
    let db_path = resolve_db_path(&data_dir);
    // Reciprocal mode-separation guard (P5 M1 B2): workflow bypasses
    // build_config, so refuse here before Db::open creates anything.
    // (Compiled out without the `security` feature, T00 Q11.)
    #[cfg(feature = "security")]
    if let Err(e) = ember::security::assert_mode_separation(
        &data_dir,
        &db_path,
        &ember::security::SecurityConfig::resolve(),
    ) {
        eprintln!(
            "workflow: {} code={} next: {}",
            e,
            e.code(),
            e.next_action()
        );
        return 1;
    }
    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("workflow: cannot open db {}: {e}", db_path.display());
            return 1;
        }
    };
    let root = data_dir.join("workflow");
    let cfg = WorkflowConfig::from_env();
    let run_id = workflow_flag(rest, "run").unwrap_or_default();
    match dispatch_workflow_cmd(cmd, rest, &db, &run_id, &root, &cfg) {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(e) => {
            eprintln!("workflow: {e}");
            1
        }
    }
}
