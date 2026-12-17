//! Gate policy runs under the caller's transaction at request, decision and use.
use super::def::{GateConfig, GateRequirement};
use super::graph::{self, Attempt, GraphError, Revision};
use rusqlite::{params, Connection};

pub(crate) fn evaluate(
    conn: &Connection,
    key: Attempt<'_>,
    config: &GateConfig,
) -> Result<Option<Revision>, GraphError> {
    let Some(artifact) = graph::artifact_on(conn, key.run_id)? else {
        return Ok(None);
    };
    // Action gates cannot opt out of either P2 check.
    let requirements = if config.action.is_some() {
        &[GateRequirement::TestPass, GateRequirement::ReviewPass][..]
    } else {
        &config.requires
    };
    for requirement in requirements {
        let (kind, independent) = match requirement {
            GateRequirement::TestPass => ("test", false),
            GateRequirement::ReviewPass => {
                ("review", config.action.is_some() || config.independent)
            }
        };
        if !satisfied(conn, key, kind, independent, config.action.is_some())? {
            return Ok(None);
        }
    }
    Ok(Some(artifact.revision))
}

// Require a pass from each contributing producer's latest attempt. A
// subsequent pass from another node cannot erase a failure or pending retry.
// Settled child branches contribute, but a failed branch cannot authorize work.
fn satisfied(
    conn: &Connection,
    key: Attempt<'_>,
    kind: &str,
    independent: bool,
    action: bool,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "WITH RECURSIVE visible(branch_id,passed) AS (
            SELECT ?2,1
            UNION
            SELECT b.branch_id,v.passed AND b.status='succeeded'
            FROM visible v JOIN branch_groups g ON g.parent_branch_id=v.branch_id
            JOIN branch_tokens b USING(group_id,run_id)
            WHERE g.run_id=?1 AND b.status IN ('succeeded','failed')
        ), current AS (
            SELECT e.node_key,e.branch_id,e.run_id,e.attempt,e.status,e.role,e.exit_code,e.actor,
              a.role AS producer,
              row_number() OVER (PARTITION BY e.node_key,e.branch_id ORDER BY e.id DESC) AS rank
            FROM workflow_evidence e JOIN run_artifacts a USING(run_id)
            JOIN run_artifact_epochs USING(run_id)
            WHERE e.run_id=?1 AND e.kind=?3 AND e.id>evidence_floor
              AND e.revision_hash=a.artifact_revision
              AND (e.branch_id='main' OR e.branch_id IN (SELECT branch_id FROM visible))
        )
        SELECT count(*)>0 AND count(*)=count(CASE WHEN
            e.status='pass' AND (?3!='test' OR e.exit_code=0)
            AND (NOT ?5 OR ?3!='review' OR (
                e.role='reviewer' AND n.role=e.role AND n.thread_id=e.actor
                AND n.port='ok' AND n.status='succeeded' AND EXISTS (
                    SELECT 1 FROM workflow_agent_jobs j WHERE j.run_id=n.run_id
                    AND j.node_key=n.node_key AND j.branch_id=n.branch_id
                    AND j.attempt=n.attempt AND j.state='settled')))
            AND (NOT ?4 OR (length(trim(e.role))>0 AND length(trim(producer))>0 AND e.role!=producer))
            AND NOT EXISTS(SELECT 1 FROM visible v WHERE v.branch_id=e.branch_id AND NOT v.passed)
            AND n.status IN ('running','succeeded')
            AND NOT EXISTS(SELECT 1 FROM node_runs newer WHERE newer.run_id=e.run_id
                AND newer.node_key=e.node_key AND newer.branch_id=e.branch_id AND newer.attempt>e.attempt)
            THEN 1 END)
        FROM current e LEFT JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
        WHERE e.rank=1",
        params![key.run_id,key.branch_id,kind,independent,action], |r| r.get(0))
}

pub(crate) fn approve_on(
    conn: &Connection,
    key: Attempt<'_>,
    revision: &Revision,
    config: &GateConfig,
    approver: &str,
) -> Result<(), GraphError> {
    graph::approve_on(conn, key, revision, config.approval_action(), approver).map(|_| ())
}

// A waiting owner must never be required to resolve an obsolete request.
// Reuse the ready handler to reevaluate after a new artifact or evidence row.
pub(crate) fn wake_pending(conn: &Connection, run_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO events(run_id,kind,payload_json,dedup_key,status,max_attempts,available_at,created_at)
         SELECT e.run_id,'node.ready',json_object('node_key',n.node_key,'branch_id',n.branch_id,'attempt',n.attempt),
             'gate:wakeup:'||e.id||':'||generation||':'||f.evidence_floor,'pending',?2,?3,?3
         FROM events e JOIN run_artifact_epochs USING(run_id)
         CROSS JOIN artifact_decision_floors f
         JOIN node_runs n ON n.run_id=e.run_id AND n.node_key=json_extract(e.payload_json,'$.node_key')
           AND n.branch_id=json_extract(e.payload_json,'$.branch_id') AND n.attempt=json_extract(e.payload_json,'$.attempt')
         WHERE e.run_id=?1 AND e.kind='node.gate_requested' AND e.status='done' AND n.status='running'
           AND NOT EXISTS(SELECT 1 FROM events WHERE dedup_key=substr(e.dedup_key,6))
         ON CONFLICT(dedup_key) DO NOTHING",
        params![run_id,crate::store::events::configured_event_max_attempts(),crate::store::now_unix()],
    )?;
    Ok(())
}
