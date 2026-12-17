//! Trusted host actions. An approved gate is necessary but never sufficient:
//! recheck the current generation and its evidence when using the grant.
use super::def::NodeConfig;
use super::graph::{self, Attempt, GraphError, Revision};
use super::{gate, manifest};
use crate::store::{now_unix, Db, ExternalActionRecord, StagingDeploymentRecord};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, DirBuilder};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::io;
use std::path::{Path, PathBuf};
use GraphError::{Invalid, Stale};

type ResultOf<T> = Result<T, GraphError>;

fn check(conn: &Connection, key: Attempt<'_>, revision: &Revision, action: &str) -> ResultOf<i64> {
    let (approval, raw): (i64, String) = conn.query_row(
        "SELECT a.id,w.config_json FROM workflow_approvals a
         JOIN run_artifact_epochs USING(run_id)
         JOIN runs r USING(run_id)
         JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
         JOIN workflow_nodes w ON w.def_id=r.def_id AND w.version=r.def_version
             AND w.node_key=n.node_key AND w.kind='gate'
         WHERE a.run_id=?1 AND a.node_key=?2 AND a.branch_id=?3 AND a.attempt=?4
           AND a.action=?5 AND a.revision_hash=?6 AND a.id>approval_floor
           AND n.status='succeeded' AND n.port='approved'
           AND r.status IN ('running','waiting_input','succeeded')
           AND (a.branch_id='main' OR EXISTS(SELECT 1 FROM branch_tokens b
                WHERE b.run_id=a.run_id AND b.branch_id=a.branch_id AND b.status IN ('active','succeeded')))
           AND NOT EXISTS(SELECT 1 FROM node_runs WHERE run_id=?1 AND node_key=?2
                 AND branch_id=?3 AND attempt>?4)
         ORDER BY a.id DESC LIMIT 1",
        params![key.run_id,key.node_key,key.branch_id,key.attempt,action,revision.hash],
        |r|Ok((r.get(0)?,r.get(1)?)),
    ).optional()?.ok_or(Stale)?;
    let NodeConfig::Gate(cfg) =
        NodeConfig::parse(key.node_key, "gate", &raw).map_err(|_| Invalid)?
    else {
        return Err(Invalid);
    };
    if cfg.approval_action() != action
        || gate::evaluate(conn, key, &cfg)?.as_ref() != Some(revision)
    {
        return Err(Stale);
    }
    Ok(approval)
}

/// Record intent once per approval. Never send, publish, change DNS or deploy.
pub fn authorize_external_action(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
    action: &str,
) -> ResultOf<ExternalActionRecord> {
    if !matches!(action, "send" | "publish" | "dns" | "deploy") {
        return Err(Invalid);
    }
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let approval_id = check(&tx, key, revision, action)?;
    let args = params![key.run_id, action, revision.hash, approval_id];
    let prior: Option<(i64, i64)> = tx
        .query_row(
            "SELECT id,created_at FROM workflow_external_actions WHERE run_id=?1 AND action=?2
         AND revision_hash=?3 AND approval_id=?4 AND external_effect=0",
            args,
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (id, created_at) = if let Some(record) = prior {
        record
    } else {
        let now = now_unix();
        tx.execute("INSERT INTO workflow_external_actions(run_id,action,revision_hash,approval_id,external_effect,created_at)
                    VALUES(?1,?2,?3,?4,0,?5)",params![key.run_id,action,revision.hash,approval_id,now])?;
        (tx.last_insert_rowid(), now)
    };
    tx.commit()?;
    Ok(ExternalActionRecord {
        id,
        run_id: key.run_id.into(),
        action: action.into(),
        revision_hash: revision.hash.clone(),
        approval_id,
        external_effect: 0,
        created_at,
    })
}

/// Publish an immutable local staging tree under the pinned data directory.
pub fn promote_to_staging(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
) -> ResultOf<StagingDeploymentRecord> {
    publish(db, key, revision, "staging_deploy", "staging")
}

/// Local private preview only. No network listener or public link is created.
pub fn create_private_preview(db: &Db, key: Attempt<'_>, revision: &Revision) -> ResultOf<PathBuf> {
    Ok(
        publish(db, key, revision, "private_preview", "private_preview")?
            .staging_path
            .into(),
    )
}

fn reserve(
    conn: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    env: &str,
    path: &Path,
) -> ResultOf<StagingDeploymentRecord> {
    let path = path.to_str().ok_or(Invalid)?;
    let prior: Option<(i64, i64, String)> = conn
        .query_row(
            "SELECT id,created_at,status FROM staging_deployments WHERE run_id=?1
         AND revision_hash=?2 AND environment=?3 AND staging_path=?4",
            params![key.run_id, revision.hash, env, path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (id, created_at, status) = if let Some(record) = prior {
        record
    } else {
        let now = now_unix();
        conn.execute("INSERT INTO staging_deployments(run_id,revision_hash,environment,staging_path,status,created_at)
                      VALUES(?1,?2,?3,?4,'pending',?5)",params![key.run_id,revision.hash,env,path,now])?;
        (conn.last_insert_rowid(), now, "pending".to_owned())
    };
    Ok(StagingDeploymentRecord {
        id,
        run_id: key.run_id.into(),
        environment: env.into(),
        revision_hash: revision.hash.clone(),
        staging_path: path.into(),
        verified_hash: None,
        status,
        created_at,
    })
}

struct Scratch<'a> {
    parent: &'a Dir,
    name: String,
}

impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        let _ = self.parent.remove_dir_all(&self.name);
    }
}

fn copy_verified(src: &Dir, dst: &Dir, data: &Dir, revision: &Revision) -> io::Result<()> {
    let entries = manifest::copy_manifest(src, dst, false, Some(&data.dir_metadata()?))?;
    let expected = revision
        .hash
        .rsplit(':')
        .next()
        .ok_or(io::ErrorKind::InvalidData)?;
    if manifest::revision_hash(&entries) != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let parents = entries
        .iter()
        .flat_map(|e| Path::new(&e.path).ancestors().skip(1))
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<std::collections::BTreeSet<_>>();
    for dir in parents.iter().rev() {
        dst.open(dir)?.sync_all()?;
    }
    dst.open(".")?.sync_all()
}

fn directory(parent: &Dir, name: &str, existing: bool) -> io::Result<Dir> {
    let mut options = DirBuilder::new();
    #[cfg(unix)]
    {
        use cap_std::fs::DirBuilderExt;
        options.mode(0o700);
    }
    match parent.create_dir_with(name, &options) {
        Err(e) if existing && e.kind() == io::ErrorKind::AlreadyExists => (),
        other => other?,
    }
    parent.open(".")?.sync_all()?;
    parent.open_dir_nofollow(name)
}

fn verify_path(dir: &Dir, path: &Path) -> io::Result<()> {
    let named = Dir::open_ambient_dir(path, cap_std::ambient_authority())?.dir_metadata()?;
    let opened = dir.dir_metadata()?;
    if named.dev() != opened.dev() || named.ino() != opened.ino() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

// Record the destination before I/O. A crash after rename is reconciled by
// verifying the existing directory, never replacing a previously deployed tree.
fn publish(
    db: &Db,
    key: Attempt<'_>,
    revision: &Revision,
    action: &str,
    env: &str,
) -> ResultOf<StagingDeploymentRecord> {
    let data = &db.command_workspace.as_ref().ok_or(Invalid)?.1;
    let base = db.command_data_path.as_ref().ok_or(Invalid)?;
    let (approval, mut record, snapshot) = {
        let mut conn = db.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let approval = check(&tx, key, revision, action)?;
        let path = base.join(env).join(approval.to_string());
        let record = reserve(&tx, key, revision, env, &path)?;
        let snapshot = graph::artifact_on(&tx, key.run_id)?.ok_or(Stale)?.snapshot;
        tx.commit()?;
        (approval, record, snapshot)
    };
    let path = Path::new(&record.staging_path);
    let name = approval.to_string();
    let parent = directory(data, env, true).map_err(|_| Invalid)?;
    let scratch_name = uuid::Uuid::new_v4().to_string();
    let dst = directory(&parent, &scratch_name, false).map_err(|_| Invalid)?;
    let scratch = Scratch {
        parent: &parent,
        name: scratch_name,
    };
    let existing = match parent.open_dir_nofollow(&name) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound && record.status == "pending" => None,
        _ => return Err(Invalid),
    };
    let source = match &existing {
        Some(dir) => dir.try_clone().map_err(|_| Invalid)?,
        None => manifest::open_snapshot(data, base, &snapshot).map_err(|_| Invalid)?,
    };
    copy_verified(&source, &dst, data, revision).map_err(|_| Invalid)?;
    let mut conn = db.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if check(&tx, key, revision, action)? != approval {
        return Err(Stale);
    }
    if existing.is_none() {
        verify_path(&dst, &base.join(env).join(&scratch.name)).map_err(|_| Invalid)?;
        parent
            .rename(&scratch.name, &parent, &name)
            .map_err(|_| Invalid)?;
        parent
            .open(".")
            .and_then(|d| d.sync_all())
            .map_err(|_| Invalid)?;
    }
    verify_path(existing.as_ref().unwrap_or(&dst), path).map_err(|_| Invalid)?;
    if tx.execute(
        "UPDATE staging_deployments SET status='deployed', verified_hash=?2
        WHERE id=?1 AND status IN ('pending','deployed')",
        params![record.id, revision.hash],
    )? != 1
    {
        return Err(Invalid);
    }
    tx.commit()?;
    record.verified_hash = Some(revision.hash.clone());
    record.status = "deployed".to_owned();
    Ok(record)
}
