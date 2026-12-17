CREATE TABLE IF NOT EXISTS workflow_agent_jobs (
    run_id TEXT NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','started','settled')),
    deadline INTEGER NOT NULL,
    brief TEXT NOT NULL,
    PRIMARY KEY (run_id,node_key,branch_id,attempt),
    FOREIGN KEY (run_id,node_key,branch_id,attempt)
        REFERENCES node_runs(run_id,node_key,branch_id,attempt) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS workflow_agent_pending ON workflow_agent_jobs(state,deadline)
    WHERE state IN ('queued','started');
