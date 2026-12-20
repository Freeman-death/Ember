//! Bind review work at enqueue, before a provider or another branch can run.
use super::*;
use crate::workflow::{graph, manifest};

pub(super) fn pin(conn: &Connection, row: &NodeRunRecord, version: i64, now: i64) -> ResultOf<()> {
    let Some(artifact) = graph::artifact_on(conn, &row.run_id).map_err(gates::error)? else {
        // Plain reviewer nodes without an artifact retain T05 semantics.
        return Ok(());
    };
    let a = NodeAttempt {
        node_key: row.node_key.clone(),
        branch_id: row.branch_id.clone(),
        attempt: row.attempt,
    };
    let mut payload = serde_json::to_value(&a)?;
    payload["role_version"] = version.into();
    payload["revision_hash"] = artifact.revision.hash.into();
    payload["generation"] = artifact.revision.generation.into();
    conn.execute(
        "INSERT INTO events(run_id,kind,payload_json,dedup_key,status,attempts,max_attempts,available_at,created_at,done_at)
         VALUES(?1,'node.review_requested',?2,?3,'done',0,1,?4,?4,?4)",
        params![row.run_id,payload.to_string(),format!("review:{}",execution_key(&row.run_id,&a)?),now])?;
    Ok(())
}

fn pinned(
    conn: &Connection,
    run: &str,
    a: &NodeAttempt,
    version: i64,
) -> ResultOf<Option<graph::Artifact>> {
    let request = conn.query_row(
        "SELECT json_extract(payload_json,'$.role_version'),json_extract(payload_json,'$.revision_hash'),
         json_extract(payload_json,'$.generation') FROM events
         WHERE run_id=?1 AND kind='node.review_requested' AND dedup_key=?2 AND status='done'",
        params![run,format!("review:{}",execution_key(run,a)?)],
        |r| Ok((r.get::<_,i64>(0)?,graph::Revision{hash:r.get(1)?,generation:r.get(2)?}))).optional()?;
    let Some((expected, revision)) = request else {
        return Ok(None);
    };
    let artifact = graph::artifact_on(conn, run)
        .map_err(gates::error)?
        .ok_or(INVALID)?;
    if expected != version || artifact.revision != revision {
        return Err(INVALID);
    }
    Ok(Some(artifact))
}

impl Db {
    /// Run the reviewer against a verified private copy. Never lend the stored
    /// tree or silently fall back to the mutable workspace after a copy error.
    pub(crate) fn review_workspace(
        &self,
        job: &AgentJob,
        root: Option<&(cap_std::fs::Dir, std::path::PathBuf)>,
    ) -> ResultOf<Option<tempfile::TempDir>> {
        if job.role != "reviewer" {
            return Ok(None);
        }
        let artifact = {
            let conn = self.lock()?;
            let (run, a) = identity(&conn, job.id)?;
            pinned(&conn, &run, &a, job.version)?
        };
        artifact
            .map(|artifact| {
                let (data, base) = root.ok_or(INVALID)?;
                let src =
                    manifest::open_snapshot(data, base, &artifact.snapshot).map_err(|_| INVALID)?;
                manifest::verified_workspace(&src, &artifact.revision.hash)
                    .map(|(temp, _)| temp)
                    .map_err(|_| INVALID)
            })
            .transpose()
    }
}

pub(super) fn record<'a>(
    conn: &Connection,
    id: i64,
    thread: &str,
    mut port: &'a str,
    summary: &str,
) -> ResultOf<&'a str> {
    let (run, a) = identity(conn, id)?;
    let (role, version): (String, i64) = conn.query_row(
        "SELECT n.role,n.role_version FROM node_runs n JOIN thread_scopes s
         USING(run_id,node_key,branch_id,attempt,thread_id)
         WHERE s.thread_id=?1 AND s.role='root' AND s.parent_thread_id IS NULL
         AND s.agent_role=n.role AND s.agent_role_version=n.role_version",
        [thread],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if role != "reviewer" {
        return Ok(port);
    }
    if let Some(artifact) = pinned(conn, &run, &a, version)? {
        // A positive verdict must not route past a missing or identical producer.
        if port == "ok"
            && !artifact
                .role
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty() && name != role)
        {
            port = "fail";
        }
        graph::record_review_on(
            conn,
            gates::key(&run, &a),
            &artifact.revision,
            thread,
            port == "ok",
            summary,
            true,
        )
        .map_err(gates::error)?;
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: graph::Attempt<'static> = graph::Attempt {
        run_id: "fixture",
        node_key: "review",
        branch_id: "main",
        attempt: 1,
    };

    fn root(dir: &std::path::Path) -> (cap_std::fs::Dir, std::path::PathBuf) {
        let path = dir.join("data").canonicalize().unwrap();
        (
            cap_std::fs::Dir::open_ambient_dir(&path, cap_std::ambient_authority()).unwrap(),
            path,
        )
    }

    fn bound(dir: &std::path::Path) -> (Db, AgentJob) {
        let db = Db::open(&dir.join("db")).unwrap();
        db.lock().unwrap().execute_batch(
            "INSERT INTO runs(run_id,def_id,def_version,status,created_by,created_at,updated_at)
            VALUES('fixture','legacy-app',1,'running','owner',1,1);
            INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,role,role_version)
            VALUES('fixture','legacy-app',1,'review','main',1,'running','reviewer',1),
                  ('fixture','legacy-app',1,'build','main',1,'running','engineer',1);
            INSERT INTO workflow_agent_jobs(run_id,node_key,branch_id,attempt,state,deadline,brief)
            VALUES('fixture','review','main',1,'queued',9223372036854775807,'inspect');"
        ).unwrap();
        let source = dir.join("src");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), "reviewed").unwrap();
        graph::snapshot(
            &db,
            graph::Attempt {
                node_key: "build",
                ..KEY
            },
            0,
            &source,
            &dir.join("data"),
        )
        .unwrap();
        let row = db
            .list_node_runs("fixture")
            .unwrap()
            .into_iter()
            .find(|n| n.node_key == KEY.node_key)
            .unwrap();
        pin(&db.lock().unwrap(), &row, 1, 1).unwrap();
        let job = db.take_agent_job().unwrap().unwrap();
        db.bind_agent(&job, "worker").unwrap();
        (db, job)
    }

    #[test]
    fn only_ok_passes_even_if_outputs_claim_otherwise() {
        for port in ["fail", "custom"] {
            let dir = tempfile::tempdir().unwrap();
            let (db, _) = bound(dir.path());
            db.complete_agent(
                "worker",
                port,
                "defects",
                &json!({"status":"pass","actor":"spoof"}),
                2,
            )
            .unwrap();
            let ev = graph::current_evidence(&db, KEY, "review")
                .unwrap()
                .unwrap();
            assert_eq!(ev.actor, "worker");
            assert_eq!(ev.status, "fail");
            assert_eq!(ev.summary, "defects");
        }
    }

    #[test]
    fn bound_reviewer_uses_pinned_copy_and_cannot_certify_resnapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (db, job) = bound(dir.path());
        let source = dir.path().join("src");
        std::fs::write(source.join("file"), "new").unwrap();
        let temp = db
            .review_workspace(&job, Some(&root(dir.path())))
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("file")).unwrap(),
            b"reviewed"
        );
        graph::snapshot(&db, KEY, 1, &source, &dir.path().join("data")).unwrap();
        assert!(db
            .complete_agent("worker", "ok", "fine", &json!({}), 2)
            .is_err());
        assert!(db.list_workflow_evidence("fixture").unwrap().is_empty());
        assert!(db.agent_pending(&job).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reviewer_refuses_redirected_snapshot_even_when_bytes_match() {
        let dir = tempfile::tempdir().unwrap();
        let (db, job) = bound(dir.path());
        let artifact = graph::current_artifact(&db, KEY.run_id).unwrap().unwrap();
        let moved = dir.path().join("moved");
        std::fs::rename(&artifact.snapshot, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &artifact.snapshot).unwrap();
        assert!(db.review_workspace(&job, Some(&root(dir.path()))).is_err());
    }

    #[test]
    fn paused_reviewer_can_settle_but_cannot_accept_public_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let (db, job) = bound(dir.path());
        let revision = graph::current_artifact(&db, KEY.run_id)
            .unwrap()
            .unwrap()
            .revision;
        db.lock()
            .unwrap()
            .execute("UPDATE runs SET status='paused' WHERE run_id='fixture'", [])
            .unwrap();
        assert!(graph::record_review(&db, KEY, &revision, "worker", true, "manual").is_err());
        db.complete_agent("worker", "ok", "done", &json!({}), 2)
            .unwrap();
        assert!(!db.agent_pending(&job).unwrap());
        assert_eq!(
            graph::current_evidence(&db, KEY, "review")
                .unwrap()
                .unwrap()
                .status,
            "pass"
        );
    }
}
