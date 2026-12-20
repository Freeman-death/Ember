//! Persist intent before spawning. A redelivery after an ambiguous crash
//! publishes a failure, never a second shell. Evidence and the completion
//! event share the same transaction.
use super::*;
use crate::workflow::{command, def::CommandConfig, graph, manifest, validate};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

type ResultOf<T> = Result<T, WorkflowRunError>;
type Outcome = Result<StartOutcome, ExecutionError>;

// Distinguish overlapping deliveries in the host from interrupted work on
// restart. SQLite remains the authority for whether a spawn is permitted.
static LIVE: LazyLock<Mutex<HashSet<(std::path::PathBuf, String)>>> = LazyLock::new(Mutex::default);

struct Live((std::path::PathBuf, String));

impl Drop for Live {
    fn drop(&mut self) {
        if let Ok(mut set) = LIVE.lock() {
            set.remove(&self.0);
        }
    }
}

// Called inside the cancellation write transaction. A command that has
// not registered yet must recheck eligibility before it can spawn.
pub(in crate::store::runs::runner) fn defer_live_cancel(
    db: &Db,
    conn: &Connection,
    id: &str,
    attempt: &NodeAttempt,
    claim: Option<EventClaim>,
    now: i64,
) -> ResultOf<bool> {
    let identity = (db.path.clone(), execution_key(id, attempt)?);
    let live = LIVE
        .lock()
        .map_err(|_| WorkflowRunError::InvalidTransition)?
        .contains(&identity);
    if !live {
        return Ok(false);
    }
    let claim = claim.ok_or(WorkflowRunError::InvalidTransition)?;
    expect_changed(conn.execute(
        "UPDATE events SET status='pending', claimed_at=NULL, lease_until=NULL, available_at=?2
         WHERE id=?1 AND status='claimed' AND EXISTS (
             SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?3)",
        params![claim.id, now.saturating_add(1), claim.generation],
    )?)?;
    Ok(true)
}

// Keep node.ready leased while the command runs. Lease expiry can cause
// concurrent redelivery, but only the publishing worker acknowledges it.
pub(super) fn dispatch(
    db: &Db,
    claim: EventClaim,
    now: i64,
    id: String,
    a: NodeAttempt,
    slots: &std::sync::Arc<tokio::sync::Semaphore>,
) -> ResultOf<HandlerOutcome> {
    let event_id = claim.id;
    let Ok(permit) = slots.clone().try_acquire_owned() else {
        // Do not count waiting for capacity as a failed delivery.
        let changed=db.lock()?.execute(
            "UPDATE events SET status='pending',claimed_at=NULL,lease_until=NULL,available_at=?2
             WHERE id=?1 AND status='claimed' AND EXISTS(SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?3)",
            params![event_id, now.saturating_add(1),claim.generation],
        )?;
        record_settlement(db, &Ok(changed == 1));
        return Ok(HandlerOutcome::Deferred);
    };
    let db = db.clone();
    let key = execution_key(&id, &a)?;
    tokio::spawn(async move {
        let _permit = permit;
        let result = db.execute_attempt(&id, a, now, Some(claim)).await;
        record_settlement(&db, &settle_delivery(&db, claim, &key, result));
    });
    Ok(HandlerOutcome::Deferred)
}

fn record_settlement(db: &Db, outcome: &ResultOf<bool>) {
    let counter = match outcome {
        Ok(true) => return,
        Ok(false) => &db.deferred_unsettled,
        Err(_) => &db.deferred_errors,
    };
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn settle_delivery(
    db: &Db,
    claim: EventClaim,
    key: &str,
    result: ResultOf<WorkflowEventApplication>,
) -> ResultOf<bool> {
    Ok(match result {
        Ok(WorkflowEventApplication::Applied) => {
            db.complete_event(claim, crate::store::now_unix())?
        }
        Ok(WorkflowEventApplication::Unchanged) => acknowledge_publication(db, claim, key)?,
        Err(WorkflowRunError::InvalidTransition) => db.release_claimed_event(claim)?,
        Err(WorkflowRunError::Store(_)) => {
            let event = db
                .get_event(claim.id)?
                .ok_or(WorkflowRunError::EventMissing)?;
            let due = crate::store::event_retry_available_at(
                crate::store::now_unix(),
                event.attempts.saturating_add(1),
            );
            db.retry_event(claim, "workflow store unavailable", due)?
        }
        Err(error) => db.fail_event(claim, &error.to_string())?,
    })
}

fn acknowledge_publication(db: &Db, claim: EventClaim, key: &str) -> ResultOf<bool> {
    Ok(db.lock()?.execute(
        "UPDATE events SET status='done',done_at=?2,claimed_at=NULL,lease_until=NULL
         WHERE id=?1 AND status='claimed' AND EXISTS(SELECT 1 FROM events WHERE dedup_key=?3)
         AND EXISTS(SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?4)",
        params![claim.id, crate::store::now_unix(), key, claim.generation],
    )? == 1)
}

pub(super) fn run(
    db: &Db,
    a: &NodeAttempt,
    work: &Work,
    key: String,
    now: i64,
    claim: Option<EventClaim>,
) -> ResultOf<WorkflowEventApplication> {
    let NodeConfig::Command(config) = &work.config else {
        return Err(WorkflowRunError::InvalidPinnedGraph);
    };
    let identity = (db.path.clone(), key.clone());
    if !LIVE
        .lock()
        .map_err(|_| WorkflowRunError::InvalidTransition)?
        .insert(identity.clone())
    {
        return Ok(WorkflowEventApplication::Unchanged);
    }
    let _live = Live(identity);
    let id = &work.attempt.run_id;
    let (artifact, env, claimed) = {
        let mut conn = db.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_current(&tx, claim)?;
        let Some((run, _)) = eligible(&tx, id, a)? else {
            return Ok(WorkflowEventApplication::Unchanged);
        };
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE dedup_key=?1)",
            [&key],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(WorkflowEventApplication::Unchanged);
        }
        let version = get_version(&tx, &run.def_id, run.def_version)?
            .ok_or(WorkflowRunError::InvalidPinnedGraph)?;
        let env = validate::command_env(&serde_json::from_str(&version.settings_json)?).ok();
        let artifact = if config.evidence.is_some() {
            graph::artifact_on(&tx, id).map_err(storage)?
        } else {
            None
        };
        let claimed = tx.execute(
            "INSERT INTO events(run_id,kind,payload_json,dedup_key,status,attempts,max_attempts,available_at,created_at,done_at)
             VALUES(?1,'node.command_started',?2,?3,'done',0,1,?4,?4,?4) ON CONFLICT(dedup_key) DO NOTHING",
            params![id,serde_json::to_string(a)?,format!("intent:{key}"),now],
        )? == 1;
        tx.commit()?;
        (artifact, env, claimed)
    };
    let result = env
        .filter(|_| claimed && (config.evidence.is_none() || artifact.is_some()))
        .and_then(|env| execute(db, work, config, &env, artifact.as_ref()));
    let published = db.publish_result(
        a,
        work,
        key,
        claim,
        |tx, payload| {
            let Some(result) = &result else {
                return Ok(Err(ExecutionError::CommandFailed));
            };
            payload["log_hash"] = Value::String(result.log_hash.clone());
            settle(tx, &work.attempt, config, artifact.as_ref(), result)
        },
        now,
    );
    // The command intent is already durable. Never replay a shell when
    // the evidence or completion insert rolls back.
    if let (Err(_) | Ok(WorkflowEventApplication::Unchanged), Some(output), Some(roots)) =
        (&published, result, &db.command_workspace)
    {
        output
            .discard(&roots.1)
            .map_err(|_| WorkflowRunError::InvalidTransition)?;
    }
    published
}

fn execute(
    db: &Db,
    work: &Work,
    config: &CommandConfig,
    env: &[String],
    artifact: Option<&graph::Artifact>,
) -> Option<command::CommandResult> {
    let roots = db.command_workspace.as_ref()?;
    let copy = artifact
        .map(|a| manifest::test_workspace(&a.snapshot, &a.revision.hash))
        .transpose()
        .ok()?;
    let workspace = copy.as_ref().map_or(&roots.0, |(_, dir)| dir);
    let db = db.clone();
    let row = &work.attempt;
    let id = row.run_id.clone();
    let attempt = NodeAttempt {
        node_key: row.node_key.clone(),
        branch_id: row.branch_id.clone(),
        attempt: row.attempt,
    };
    let cancelled = move || {
        if db.command_slots.as_ref().is_some_and(|s| s.is_closed()) {
            return true;
        }
        let Ok(conn) = db.lock() else { return true };
        !matches!(eligible(&conn, &id, &attempt), Ok(Some(_)))
    };
    if cancelled() {
        return None;
    }
    command::execute(workspace, &roots.1, row, config, env, cancelled).ok()
}

fn storage(error: graph::GraphError) -> WorkflowRunError {
    match error {
        graph::GraphError::Storage(e) => e.into(),
        graph::GraphError::Store(e) => e.into(),
        _ => WorkflowRunError::InvalidTransition,
    }
}

fn settle(
    tx: &Connection,
    row: &NodeRunRecord,
    config: &CommandConfig,
    artifact: Option<&graph::Artifact>,
    result: &command::CommandResult,
) -> ResultOf<Outcome> {
    if let Some(artifact) = artifact {
        let key = graph::Attempt {
            run_id: &row.run_id,
            node_key: &row.node_key,
            branch_id: &row.branch_id,
            attempt: row.attempt,
        };
        let test = graph::TestResult {
            command: &config.command,
            exit_code: result.exit_code,
            log_path: &result.log_path,
            log_hash: &result.log_hash,
        };
        match graph::record_test_on(tx, key, &artifact.revision, &test) {
            Ok(_) => (),
            Err(graph::GraphError::Stale | graph::GraphError::Inactive) => {
                return Ok(Err(ExecutionError::CommandFailed))
            }
            Err(e) => return Err(storage(e)),
        }
    }
    Ok(Ok(StartOutcome::Completed {
        port: if result.exit_code == 0 { "ok" } else { "fail" }.into(),
        output: serde_json::json!({"exit_code":result.exit_code,"log_path":result.log_path,"tail":result.tail}),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_publication_and_capacity_require_current_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.db");
        let a = Db::open(&path).unwrap();
        let b = Db::open(&path).unwrap();
        a.enqueue_event(&NewEvent::new(None, "node.ready", "{}", "ready", 100))
            .unwrap();
        let old = a.claim_batch(1, 100, 5).unwrap()[0].claim();
        b.reclaim_expired_leases(105).unwrap();
        let fresh = b.claim_batch(1, 105, 5).unwrap()[0].claim();
        let attempt = NodeAttempt {
            node_key: "run".into(),
            branch_id: "main".into(),
            attempt: 1,
        };
        let key = execution_key("workflow", &attempt).unwrap();
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        dispatch(&a, old, 106, "workflow".into(), attempt, &slots).unwrap();
        assert!(require_current(&a.lock().unwrap(), Some(old)).is_err());
        require_current(&b.lock().unwrap(), Some(fresh)).unwrap();
        assert!(!acknowledge_publication(&b, fresh, &key).unwrap());
        let publication = NewEvent::new(None, "node.completed", "{}", &key, 106);
        assert!(matches!(
            a.enqueue_event(&publication).unwrap(),
            EnqueueResult::Inserted(_)
        ));
        assert_eq!(
            b.enqueue_event(&publication).unwrap(),
            EnqueueResult::Duplicate
        );
        assert!(!acknowledge_publication(&a, old, &key).unwrap());
        b.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER abort_done BEFORE UPDATE ON events
          BEGIN SELECT RAISE(ABORT,'private failure'); END;",
            )
            .unwrap();
        record_settlement(
            &b,
            &settle_delivery(&b, fresh, &key, Ok(WorkflowEventApplication::Applied)),
        );
        assert_eq!(
            b.deferred_errors.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        assert_eq!(
            a.deferred_unsettled
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        b.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER abort_done")
            .unwrap();
        assert!(acknowledge_publication(&b, fresh, &key).unwrap());
        assert!(!acknowledge_publication(&b, fresh, &key).unwrap());
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[test]
    fn cancellation_waits_for_live_command_without_spending_retry_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("cancel.db")).unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO workflow_defs (def_id,name,created_at) VALUES ('d','d',1);
             INSERT INTO workflow_def_versions (def_id,version,status,created_at)
               VALUES ('d',1,'draft',1);
             INSERT INTO workflow_nodes (def_id,version,node_key,kind) VALUES ('d',1,'s','command');
             INSERT INTO runs (run_id,def_id,def_version,status,created_by,created_at,updated_at)
               VALUES ('r','d',1,'cancelling','test',1,1);
             INSERT INTO node_runs (run_id,def_id,def_version,node_key,attempt,status)
               VALUES ('r','d',1,'s',1,'running');",
            )
            .unwrap();
        let a = NodeAttempt {
            node_key: "s".into(),
            branch_id: "main".into(),
            attempt: 1,
        };
        let live = Live((db.path.clone(), execution_key("r", &a).unwrap()));
        assert!(LIVE.lock().unwrap().insert(live.0.clone()));
        db.enqueue_event(&NewEvent::new(
            Some("r".into()),
            "node.cancel_requested",
            serde_json::to_string(&a).unwrap(),
            "cancel",
            1,
        ))
        .unwrap();
        let first = db.claim_batch(1, 1, 10).unwrap()[0].claim();
        db.apply_claimed_workflow_event(first, 1).unwrap();
        assert_eq!(
            db.get_run("r").unwrap().unwrap().status,
            RunStatus::Cancelling
        );
        assert!(!db.complete_event(first, 1).unwrap());
        assert!(db.claim_batch(1, 1, 10).unwrap().is_empty());
        drop(live);
        let next = db.claim_batch(1, 2, 10).unwrap().remove(0);
        assert_eq!(next.attempts, 0);
        db.apply_claimed_workflow_event(next.claim(), 2).unwrap();
        assert!(db.complete_event(next.claim(), 2).unwrap());
        assert_eq!(
            db.get_run("r").unwrap().unwrap().status,
            RunStatus::Cancelled
        );
    }
}
