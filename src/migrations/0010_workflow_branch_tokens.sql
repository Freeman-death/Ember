-- One group per fan-out attempt, including repeated visits on the same branch.
CREATE TABLE IF NOT EXISTS branch_groups (
    group_id INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL,
    def_id TEXT NOT NULL,
    def_version INTEGER NOT NULL,
    source_node TEXT NOT NULL,
    parent_branch_id TEXT NOT NULL,
    source_attempt INTEGER NOT NULL,
    join_node TEXT NOT NULL,
    join_attempt INTEGER CHECK (join_attempt IS NULL OR
        (typeof(join_attempt) = 'integer' AND join_attempt > 0 AND result IS NOT NULL)),
    max_concurrency INTEGER NOT NULL CHECK (
        typeof(max_concurrency) = 'integer' AND max_concurrency > 0
    ),
    result TEXT CHECK (result IN ('ok', 'fail')),
    UNIQUE (run_id, source_node, parent_branch_id, source_attempt),
    UNIQUE (group_id, run_id),
    UNIQUE (run_id, join_node, parent_branch_id, join_attempt),
    FOREIGN KEY (run_id, join_node, parent_branch_id, join_attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, def_id, def_version) REFERENCES runs(run_id, def_id, def_version),
    FOREIGN KEY (run_id, source_node, parent_branch_id, source_attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt),
    FOREIGN KEY (def_id, def_version, join_node)
        REFERENCES workflow_nodes(def_id, version, node_key)
);

-- Save the target after traversal guards so a pending item can resume without
-- consuming the same edge twice. Branch IDs are unique within each run.
CREATE TABLE IF NOT EXISTS branch_tokens (
    group_id INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0),
    edge_id TEXT NOT NULL,
    target_node TEXT NOT NULL,
    input_json TEXT,
    status TEXT NOT NULL CHECK (status IN (
        'pending', 'active', 'cancelling', 'cancelled', 'succeeded', 'failed'
    )),
    output_json TEXT,
    PRIMARY KEY (group_id, ordinal),
    UNIQUE (run_id, branch_id),
    FOREIGN KEY (group_id, run_id) REFERENCES branch_groups(group_id, run_id)
);

CREATE INDEX IF NOT EXISTS idx_branch_tokens_refill
    ON branch_tokens(group_id, status, ordinal);
