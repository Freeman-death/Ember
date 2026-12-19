//! Workflow tables (moved verbatim from store.rs, T00 Q5).

use super::{
    now_unix, Db, ExternalActionRecord, SqliteStoreError, StagingDeploymentRecord,
    WorkflowApprovalRecord, WorkflowEvidenceRecord, WorkflowRunRecord, WorkflowStageRecord,
};
use rusqlite::{params, OptionalExtension};

impl Db {
    // A P2 run stays under legacy control until the compatibility cutover.
    // Native graph runs using a seeded definition have no workflow_runs row.
    pub(crate) fn legacy_workflow_on(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> Result<bool, SqliteStoreError> {
        let mut stmt =
            conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE run_id=?1)")?;
        Ok(stmt.query_row([id], |row| row.get(0))?)
    }

    pub fn insert_workflow_run(&self, run: &WorkflowRunRecord) -> Result<(), SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        crate::migrate::ensure_legacy_seed(&tx, &run.kind)?;
        tx.prepare_cached("INSERT INTO workflow_runs (run_id, kind, title, created_by, template_version, status, current_stage, artifact_revision, artifact_manifest_json, artifact_source, artifact_snapshot, rework_attempts, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")?.execute(
            params![run.run_id, run.kind, run.title, run.created_by, run.template_version, run.status, run.current_stage, run.artifact_revision, run.artifact_manifest_json, run.artifact_source, run.artifact_snapshot, run.rework_attempts, run.created_at, run.updated_at],
        )
        ?;
        let stages = approved_path(&tx, &run.run_id)?;
        let first = stages.first().ok_or_else(invalid_seed)?;
        tx.execute(
            "UPDATE workflow_runs SET current_stage=?2 WHERE run_id=?1",
            params![run.run_id, first],
        )?;
        for (ordinal, key) in (0_i64..).zip(&stages) {
            tx.prepare_cached("INSERT INTO workflow_stages (run_id, stage_key, ordinal, template_version, status, created_at, updated_at) VALUES (?1,?2,?3,?4,'pending',?5,?5)")?.execute(
                params![run.run_id, key, ordinal, run.template_version, run.created_at],
            )
            ?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_workflow_run(
        &self,
        run_id: &str,
    ) -> Result<Option<WorkflowRunRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .prepare_cached("SELECT run_id, kind, title, created_by, template_version, status, current_stage, artifact_revision, artifact_manifest_json, artifact_source, artifact_snapshot, rework_attempts, created_at, updated_at FROM workflow_runs WHERE run_id=?1")?.query_row(
                params![run_id],
                |r| {
                    Ok(WorkflowRunRecord {
                        run_id: r.get(0)?,
                        kind: r.get(1)?,
                        title: r.get(2)?,
                        created_by: r.get(3)?,
                        template_version: r.get(4)?,
                        status: r.get(5)?,
                        current_stage: r.get(6)?,
                        artifact_revision: r.get(7)?,
                        artifact_manifest_json: r.get(8)?,
                        artifact_source: r.get(9)?,
                        artifact_snapshot: r.get(10)?,
                        rework_attempts: r.get(11)?,
                        created_at: r.get(12)?,
                        updated_at: r.get(13)?,
                    })
                },
            )
            .optional()
            ?;
        Ok(row)
    }

    // One column per bound parameter: the UPDATE binds every artifact
    // column in one statement, hence the wide signature.
    #[allow(clippy::too_many_arguments)]
    pub fn update_workflow_run_artifact(
        &self,
        run_id: &str,
        revision: &str,
        manifest_json: &str,
        source: &str,
        snapshot: &str,
        status: &str,
        current_stage: &str,
    ) -> Result<(), SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.prepare_cached("UPDATE workflow_runs SET artifact_revision=?2, artifact_manifest_json=?3, artifact_source=?4, artifact_snapshot=?5, status=?6, current_stage=?7, updated_at=?8 WHERE run_id=?1")?.execute(
            params![run_id, revision, manifest_json, source, snapshot, status, current_stage, now_unix()],
        )
        ?;
        reset_stages(&tx, run_id, current_stage)?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_workflow_run_status(
        &self,
        run_id: &str,
        status: &str,
        current_stage: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        Self::set_workflow_run_status_on(&conn, run_id, status, current_stage)?;
        Ok(())
    }

    fn set_workflow_run_status_on(
        conn: &rusqlite::Connection,
        run_id: &str,
        status: &str,
        current_stage: &str,
    ) -> Result<usize, SqliteStoreError> {
        Ok(conn.prepare_cached(
            "UPDATE workflow_runs SET status=?2, current_stage=?3, updated_at=?4 WHERE run_id=?1",
        )?
        .execute(params![run_id, status, current_stage, now_unix()])?)
    }

    pub fn list_workflow_stages(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowStageRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT run_id, stage_key, ordinal, template_version, status, created_at, updated_at FROM workflow_stages WHERE run_id=?1 ORDER BY ordinal ASC",
            )
            ?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(WorkflowStageRecord {
                run_id: r.get(0)?,
                stage_key: r.get(1)?,
                ordinal: r.get(2)?,
                template_version: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_workflow_stage_status(
        &self,
        run_id: &str,
        stage_key: &str,
        status: &str,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        Self::set_workflow_stage_status_on(&conn, run_id, stage_key, status)?;
        Ok(())
    }

    fn set_workflow_stage_status_on(
        conn: &rusqlite::Connection,
        run_id: &str,
        stage_key: &str,
        status: &str,
    ) -> Result<usize, SqliteStoreError> {
        Ok(conn.prepare_cached(
            "UPDATE workflow_stages SET status=?3, updated_at=?4 WHERE run_id=?1 AND stage_key=?2",
        )?
        .execute(params![run_id, stage_key, status, now_unix()])?)
    }

    // Capture before reading the run. A concurrent snapshot (even of
    // identical bytes) must invalidate work already in progress.
    pub(crate) fn workflow_generation(
        &self,
        run_id: &str,
    ) -> Result<Option<i64>, SqliteStoreError> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT generation FROM run_artifact_epochs WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn insert_workflow_evidence(
        &self,
        ev: &WorkflowEvidenceRecord,
    ) -> Result<i64, SqliteStoreError> {
        self.insert_current_evidence(ev, self.workflow_generation(&ev.run_id)?)
    }

    pub(crate) fn insert_current_evidence(
        &self,
        ev: &WorkflowEvidenceRecord,
        generation: Option<i64>,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        let written = conn.execute(
            "INSERT INTO workflow_evidence
             (run_id, stage_key, node_key, kind, status, revision_hash, actor,
              command, exit_code, log_path, log_hash, summary, created_at)
             SELECT ?1,?2,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12
             FROM workflow_stages JOIN run_artifacts USING(run_id)
             JOIN run_artifact_epochs USING(run_id)
             WHERE run_id=?1 AND stage_key=?2
               AND artifact_revision=?5 AND generation=?13",
            params![
                ev.run_id,
                ev.stage_key,
                ev.kind,
                ev.status,
                ev.revision_hash,
                ev.actor,
                ev.command,
                ev.exit_code,
                ev.log_path,
                ev.log_hash,
                ev.summary,
                ev.created_at,
                generation
            ],
        )?;
        if written != 1 {
            return Err(SqliteStoreError::Database {
                operation: "record legacy workflow decision",
                kind: "missing legacy stage or stale snapshot",
            });
        }
        Ok(conn.last_insert_rowid())
    }

    pub fn list_workflow_evidence(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowEvidenceRecord>, SqliteStoreError> {
        self.workflow_evidence(run_id, false)
    }

    pub(crate) fn workflow_evidence(
        &self,
        run_id: &str,
        current_only: bool,
    ) -> Result<Vec<WorkflowEvidenceRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, stage_key, kind, status, revision_hash, actor, command, exit_code, log_path, log_hash, summary, created_at FROM workflow_evidence
                 WHERE run_id=?1
                   AND id > CASE WHEN ?2 THEN
                     (SELECT evidence_floor FROM run_artifact_epochs WHERE run_id=?1)
                     ELSE 0 END
                   AND (NOT ?2 OR revision_hash=(
                     SELECT artifact_revision FROM run_artifacts WHERE run_id=?1
                   )) ORDER BY id ASC",
            )
            ?;
        let rows = stmt.query_map(params![run_id, current_only], |r| {
            Ok(WorkflowEvidenceRecord {
                id: r.get(0)?,
                run_id: r.get(1)?,
                stage_key: r.get(2)?,
                kind: r.get(3)?,
                status: r.get(4)?,
                revision_hash: r.get(5)?,
                actor: r.get(6)?,
                command: r.get(7)?,
                exit_code: r.get(8)?,
                log_path: r.get(9)?,
                log_hash: r.get(10)?,
                summary: r.get(11)?,
                created_at: r.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn insert_workflow_approval(
        &self,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approver: &str,
    ) -> Result<i64, SqliteStoreError> {
        let generation = self.workflow_generation(run_id)?;
        let conn = self.lock()?;
        Self::insert_current_approval(&conn, run_id, action, revision_hash, approver, generation)
    }

    /// A failed stage transition must not leave a usable grant behind.
    pub(crate) fn approve_workflow_action(
        &self,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approver: &str,
        generation: Option<i64>,
    ) -> Result<i64, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let id = Self::insert_current_approval(
            &tx,
            run_id,
            action,
            revision_hash,
            approver,
            generation,
        )?;
        if matches!(action, "staging_deploy" | "private_preview")
            && (Self::set_workflow_stage_status_on(&tx, run_id, "approve", "done")? != 1
                || Self::set_workflow_stage_status_on(&tx, run_id, action, "running")? != 1
                || Self::set_workflow_run_status_on(&tx, run_id, "running", action)? != 1)
        {
            return Err(SqliteStoreError::Database {
                operation: "advance approved workflow",
                kind: "missing stage or run",
            });
        }
        tx.commit()?;
        Ok(id)
    }

    fn insert_current_approval(
        conn: &rusqlite::Connection,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approver: &str,
        generation: Option<i64>,
    ) -> Result<i64, SqliteStoreError> {
        let written = conn.execute(
            "INSERT INTO workflow_approvals
             (run_id, stage_key, node_key, action, revision_hash, approver, created_at)
             SELECT ?1,'approve','approve',?2,?3,?4,?5
             FROM workflow_stages JOIN run_artifacts USING(run_id)
             JOIN run_artifact_epochs USING(run_id)
             WHERE run_id=?1 AND stage_key='approve'
               AND artifact_revision=?3 AND generation=?6",
            params![
                run_id,
                action,
                revision_hash,
                approver,
                now_unix(),
                generation
            ],
        )?;
        if written != 1 {
            return Err(SqliteStoreError::Database {
                operation: "record legacy workflow decision",
                kind: "missing legacy stage or stale snapshot",
            });
        }
        Ok(conn.last_insert_rowid())
    }

    pub fn list_workflow_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<WorkflowApprovalRecord>, SqliteStoreError> {
        self.workflow_approvals(run_id, false)
    }

    pub(crate) fn workflow_approvals(
        &self,
        run_id: &str,
        current_only: bool,
    ) -> Result<Vec<WorkflowApprovalRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, stage_key, action, revision_hash, approver, created_at FROM workflow_approvals
                 WHERE run_id=?1
                   AND id > CASE WHEN ?2 THEN
                     (SELECT approval_floor FROM run_artifact_epochs WHERE run_id=?1)
                     ELSE 0 END
                   AND (NOT ?2 OR revision_hash=(
                     SELECT artifact_revision FROM run_artifacts WHERE run_id=?1
                   )) ORDER BY id ASC",
            )
            ?;
        let rows = stmt.query_map(params![run_id, current_only], |r| {
            Ok(WorkflowApprovalRecord {
                id: r.get(0)?,
                run_id: r.get(1)?,
                stage_key: r.get(2)?,
                action: r.get(3)?,
                revision_hash: r.get(4)?,
                approver: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Record one rework attempt and move the run in the same tx.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_workflow_rework(
        &self,
        run_id: &str,
        stage_key: &str,
        attempt: i64,
        reason: &str,
        evidence_id: i64,
        status: &str,
        current_stage: &str,
    ) -> Result<i64, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.prepare_cached("INSERT INTO workflow_rework (run_id, stage_key, attempt, reason, evidence_id, created_at) VALUES (?1,?2,?3,?4,?5,?6)")?.execute(
            params![run_id, stage_key, attempt, reason, evidence_id, now_unix()],
        )
        ?;
        let id = tx.last_insert_rowid();
        tx.prepare_cached("UPDATE workflow_runs SET rework_attempts=?2, status=?3, current_stage=?4, updated_at=?5 WHERE run_id=?1")?.execute(
            params![run_id, attempt, status, current_stage, now_unix()],
        )
        ?;
        if status == "escalated" {
            tx.execute("UPDATE workflow_stages SET status='failed',updated_at=?3 WHERE run_id=?1 AND stage_key=?2",params![run_id,stage_key,now_unix()])?;
        } else {
            reset_stages(&tx, run_id, current_stage)?;
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn insert_staging_deployment(
        &self,
        d: &StagingDeploymentRecord,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO staging_deployments (run_id, environment, revision_hash, staging_path, verified_hash, status, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![d.run_id, d.environment, d.revision_hash, d.staging_path, d.verified_hash, d.status, d.created_at],
        )
        ?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_staging_deployments(
        &self,
        run_id: &str,
    ) -> Result<Vec<StagingDeploymentRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, environment, revision_hash, staging_path, verified_hash, status, created_at FROM staging_deployments WHERE run_id=?1 ORDER BY id ASC",
            )
            ?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(StagingDeploymentRecord {
                id: r.get(0)?,
                run_id: r.get(1)?,
                environment: r.get(2)?,
                revision_hash: r.get(3)?,
                staging_path: r.get(4)?,
                verified_hash: r.get(5)?,
                status: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn insert_external_action(
        &self,
        run_id: &str,
        action: &str,
        revision_hash: &str,
        approval_id: i64,
    ) -> Result<i64, SqliteStoreError> {
        let conn = self.lock()?;
        // A snapshot may have superseded the approval since the use-time check.
        let written = conn.execute(
            "INSERT INTO workflow_external_actions
             (run_id, action, revision_hash, approval_id, external_effect, created_at)
             SELECT ?1,?2,?3,?4,0,?5 FROM workflow_approvals AS a
             JOIN run_artifacts USING(run_id) JOIN run_artifact_epochs USING(run_id)
             WHERE run_id=?1 AND a.action=?2 AND a.revision_hash=?3
               AND artifact_revision=?3 AND a.id=?4 AND a.id>approval_floor",
            params![run_id, action, revision_hash, approval_id, now_unix()],
        )?;
        if written != 1 {
            return Err(SqliteStoreError::Database {
                operation: "record legacy external action",
                kind: "missing or stale approval",
            });
        }
        Ok(conn.last_insert_rowid())
    }

    pub fn list_external_actions(
        &self,
        run_id: &str,
    ) -> Result<Vec<ExternalActionRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT id, run_id, action, revision_hash, approval_id, external_effect, created_at FROM workflow_external_actions WHERE run_id=?1 ORDER BY id ASC",
            )
            ?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(ExternalActionRecord {
                id: r.get(0)?,
                run_id: r.get(1)?,
                action: r.get(2)?,
                revision_hash: r.get(3)?,
                approval_id: r.get(4)?,
                external_effect: r.get(5)?,
                created_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn invalid_seed() -> SqliteStoreError {
    SqliteStoreError::Database {
        operation: "resolve legacy workflow",
        kind: "invalid pinned workflow definition",
    }
}

/// Migration 0017 selects the published or archived v1 seed (including
/// the reserved fallback when a user owns the preferred ID). Recompute
/// its canonical checksum before following any edges, in the insert transaction.
fn approved_path(
    conn: &rusqlite::Connection,
    run_id: &str,
) -> Result<Vec<String>, SqliteStoreError> {
    use crate::workflow::{
        canonical::canonical_checksum,
        def::{WorkflowDefinition, WorkflowVersion},
    };
    let definition = conn.query_row(
        "SELECT d.def_id,d.name,d.description,d.created_at
         FROM runs r JOIN workflow_defs d USING(def_id)
         WHERE r.run_id=?1 AND r.def_version=1",
        [run_id],
        |r| {
            Ok(WorkflowDefinition {
                def_id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                created_at: r.get(3)?,
            })
        },
    )?;
    let id = &definition.def_id;
    let record = super::workflow_defs::get_version(conn, id, 1)?.ok_or_else(invalid_seed)?;
    let version = WorkflowVersion::try_from(record).map_err(|_| invalid_seed())?;
    let graph = super::workflow_defs::load_graph(conn, id, 1).map_err(|_| invalid_seed())?;
    let digest = canonical_checksum(&definition, &version, &graph).map_err(|_| invalid_seed())?;
    if version.checksum.as_ref() != Some(&digest) {
        return Err(invalid_seed());
    }
    let mut cursor = "start";
    let mut stages = Vec::new();
    for _ in 0..graph.nodes.len() {
        let port = if cursor == "start" { "ok" } else { "approved" };
        let mut edges = graph
            .edges
            .iter()
            .filter(|e| e.from_node == cursor && e.from_port == port);
        let edge = edges.next().ok_or_else(invalid_seed)?;
        if edges.next().is_some() {
            return Err(invalid_seed());
        }
        cursor = &edge.to_node;
        if cursor == "succeeded" {
            return Ok(stages);
        }
        stages.push(cursor.to_owned());
    }
    Err(invalid_seed())
}

/// Existing runs keep their own persisted order across snapshots and retries.
fn reset_stages(
    conn: &rusqlite::Connection,
    run_id: &str,
    active: &str,
) -> Result<(), SqliteStoreError> {
    let ordinal: i64 = conn.query_row(
        "SELECT ordinal FROM workflow_stages WHERE run_id=?1 AND stage_key=?2",
        [run_id, active],
        |r| r.get(0),
    )?;
    conn.execute(
        "UPDATE workflow_stages SET status=CASE
        WHEN stage_key=?2 THEN 'running' WHEN ordinal<?3 THEN 'done' ELSE 'pending' END,
        updated_at=?4 WHERE run_id=?1",
        params![run_id, active, ordinal, now_unix()],
    )?;
    Ok(())
}

#[cfg(test)]
mod approval_faults;
