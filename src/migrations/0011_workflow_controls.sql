-- Keep command receipts independent of queue retention. The queue uses
-- AUTOINCREMENT IDs, so pruning a completed event cannot recycle its ID.
CREATE TABLE IF NOT EXISTS workflow_commands (
    event_id INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    applied_at INTEGER NOT NULL
);

-- Both attempts must belong to the same node, run and branch.
CREATE TABLE IF NOT EXISTS workflow_reruns (
    run_id TEXT NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    predecessor_attempt INTEGER NOT NULL CHECK (predecessor_attempt < attempt),
    -- A rerun that ends a token may wait for other branches before the join exists.
    join_group_id INTEGER,
    FOREIGN KEY (join_group_id, run_id) REFERENCES branch_groups(group_id, run_id),
    PRIMARY KEY (run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, node_key, branch_id, attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, node_key, branch_id, predecessor_attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt)
);

CREATE TABLE IF NOT EXISTS workflow_holds (
    run_id TEXT NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('step', 'breakpoint', 'rerun')),
    PRIMARY KEY (run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, node_key, branch_id, attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt)
);
