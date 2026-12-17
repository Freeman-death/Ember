use ember::config::{resolve_data_dir, resolve_db_path, WorkflowConfig};
use ember::store::Db;
use ember::workflow as ember_workflow;
use std::path::PathBuf;

use super::args::workflow_flag;

/// Typed errors for the workflow CLI boundary (T00b B4). Converted to
/// user-visible text in exactly one place: the `eprintln!` in
/// `run_workflow_cli`. `Workflow` delegates to `WorkflowError`'s
/// sanitized `Display` (no absolute paths, raw SQL, or secrets).
#[derive(Debug, thiserror::Error)]
enum WorkflowCliError {
    #[error("invalid workflow event")]
    InvalidCommand,
    #[error("{0}")]
    Workflow(#[from] ember_workflow::WorkflowError),
    #[error("{0}")]
    MissingFlag(&'static str),
    #[error("unknown workflow command '{command}'")]
    UnknownCommand { command: String },
    #[error("evidence={evidence_id} status=fail exit={exit_code} command={command}")]
    TestFailed {
        evidence_id: i64,
        exit_code: i64,
        command: String,
    },
}

fn create(rest: &[String], db: &Db, run_id: &str) -> Result<String, WorkflowCliError> {
    let kind = workflow_flag(rest, "kind").ok_or(WorkflowCliError::MissingFlag(
        "create requires --kind app|service",
    ))?;
    let title = workflow_flag(rest, "title").unwrap_or_default();
    let created_by = workflow_flag(rest, "created-by").unwrap_or_else(|| "operator".into());
    let id = run_id
        .parse()
        .map_err(|_| WorkflowCliError::InvalidCommand)?;
    let id = ember_workflow::create_run_with_id(db, id, &kind, &title, &created_by)?;
    Ok(format!("run={id} kind={kind}"))
}

fn dispatch_workflow_cmd(
    cmd: &str,
    rest: &[String],
    db: &Db,
    run_id: &str,
    root: &std::path::Path,
    cfg: &WorkflowConfig,
) -> Result<String, WorkflowCliError> {
    match cmd {
        "create" => create(rest, db, run_id),
        "snapshot" => {
            let source = workflow_flag(rest, "source").ok_or(WorkflowCliError::MissingFlag(
                "snapshot requires --source DIR",
            ))?;
            let rev = ember_workflow::snapshot_artifact(db, run_id, &PathBuf::from(&source), root)?;
            Ok(format!("run={run_id} revision={rev}"))
        }
        "test" => run_workflow_test_cmd(rest, db, run_id, root, cfg),
        "review" => {
            let reviewer = workflow_flag(rest, "reviewer").ok_or(WorkflowCliError::MissingFlag(
                "review requires --reviewer ID",
            ))?;
            let verdict = workflow_flag(rest, "verdict").unwrap_or_else(|| "pass".into());
            let summary = workflow_flag(rest, "summary").unwrap_or_default();
            let ev = ember_workflow::record_review_evidence(
                db, run_id, &reviewer, &verdict, &summary, cfg,
            )?;
            Ok(format!("evidence={} verdict={verdict}", ev.id))
        }
        "approve" => {
            let action = workflow_flag(rest, "action")
                .ok_or(WorkflowCliError::MissingFlag("approve requires --action"))?;
            let revision = workflow_flag(rest, "revision").ok_or(WorkflowCliError::MissingFlag(
                "approve requires --revision HASH",
            ))?;
            let approver = workflow_flag(rest, "approver").unwrap_or_else(|| "operator".into());
            let id = ember_workflow::approve(db, run_id, &action, &approver, &revision)?;
            Ok(format!("approval={id} action={action} revision={revision}"))
        }
        "promote" => {
            let dep = ember_workflow::promote_to_staging(db, run_id, &root.join("staging"))?;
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
            let dest = ember_workflow::create_private_preview(db, run_id, &root.join("previews"))?;
            Ok(format!("private preview path={}", dest.display()))
        }
        "external" => {
            let action = workflow_flag(rest, "action").ok_or(WorkflowCliError::MissingFlag(
                "external requires --action send|publish|dns",
            ))?;
            let rec = ember_workflow::authorize_external_action(db, run_id, &action)?;
            Ok(format!(
                "external action={} id={} external_effect={} (recorded only, no effect performed)",
                rec.action, rec.id, rec.external_effect
            ))
        }
        "verify-staging" => {
            let verified = ember_workflow::verify_staging(db, run_id, &root.join("staging"))?;
            Ok(format!("staging verified revision={verified}"))
        }
        "status" => ember_workflow::status_summary(db, run_id).map_err(WorkflowCliError::Workflow),
        other => Err(WorkflowCliError::UnknownCommand {
            command: other.to_string(),
        }),
    }
}

fn run_workflow_test_cmd(
    rest: &[String],
    db: &Db,
    run_id: &str,
    root: &std::path::Path,
    cfg: &WorkflowConfig,
) -> Result<String, WorkflowCliError> {
    let command = workflow_flag(rest, "command")
        .ok_or(WorkflowCliError::MissingFlag("test requires --command CMD"))?;
    let run = ember_workflow::get_run(db, run_id)?;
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
    )?;
    if ev.status != "pass" {
        return Err(WorkflowCliError::TestFailed {
            evidence_id: ev.id,
            exit_code: ev.exit_code.unwrap_or(-1),
            command,
        });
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
        // Sanitized boundary (T00b B4): the raw separation error embeds
        // configured absolute paths; print only the static code/next
        // guidance, matching the Db::open failure text below.
        eprintln!(
            "workflow: cannot open db: mode separation violated code={} next: {}",
            e.code(),
            e.next_action()
        );
        return 1;
    }
    if cmd == "defs" {
        return super::workflow_def_cmd::run(rest, &data_dir, &db_path);
    }
    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("workflow: cannot open db: {e}");
            return 1;
        }
    };
    let root = data_dir.join("workflow");
    let cfg = WorkflowConfig::from_env();
    let run_id = workflow_flag(rest, "run").unwrap_or_default();
    eprintln!("ember workflow is deprecated for legacy operations. Migrate to ember workflow defs and ember run.");
    let result = db.dispatch_legacy_command(cmd, &run_id, |verb, run| {
        dispatch_workflow_cmd(verb, rest, &db, run, &root, &cfg)
    });
    let result = match result {
        Ok(inner) => inner,
        Err(e) => {
            eprintln!("workflow: {e}");
            return 1;
        }
    };
    match result {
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
