CREATE TABLE IF NOT EXISTS agent_call_approvals (
    request_id TEXT PRIMARY KEY NOT NULL,
    thread_id TEXT NOT NULL,
    call_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    summary TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    decision INTEGER CHECK(decision IN (0,1)),
    decided_at INTEGER,
    consumed_at INTEGER,
    UNIQUE(thread_id,call_id)
);
CREATE INDEX IF NOT EXISTS workflow_pending_approvals ON agent_call_approvals(created_at)
    WHERE decision IS NULL AND consumed_at IS NULL;

CREATE VIEW IF NOT EXISTS live_agent_calls AS
SELECT j.rowid AS job_id, s.thread_id, s.run_id, s.node_key, j.deadline
FROM thread_scopes s JOIN workflow_agent_jobs j USING(run_id,node_key,branch_id,attempt)
JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
JOIN runs r USING(run_id)
WHERE n.thread_id=s.thread_id AND j.state='started' AND n.status='running'
AND r.status IN ('running','waiting_input','paused')
AND (n.branch_id='main' OR EXISTS (
    SELECT 1 FROM branch_tokens b
    WHERE b.run_id=n.run_id AND b.branch_id=n.branch_id AND b.status='active'
));
