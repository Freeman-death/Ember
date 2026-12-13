-- Persist the exact graph version for each run. Child records must belong
-- both to that run and to a node or edge in its pinned version.
CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT NOT NULL PRIMARY KEY,
    def_id TEXT NOT NULL,
    def_version INTEGER NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    mode TEXT NOT NULL DEFAULT 'auto' CHECK (mode IN ('auto', 'step')),
    status TEXT NOT NULL CHECK (status IN (
        'pending', 'running', 'waiting_input', 'paused', 'cancelling',
        'succeeded', 'failed', 'escalated', 'cancelled'
    )),
    input_json TEXT NOT NULL DEFAULT '{}',
    settings_json TEXT NOT NULL DEFAULT '{}',
    created_by TEXT NOT NULL,
    cost_usd REAL CHECK (cost_usd IS NULL OR
        (typeof(cost_usd) = 'real' AND cost_usd >= 0 AND cost_usd <= 1.7976931348623157e308)),
    tokens INTEGER NOT NULL DEFAULT 0 CHECK (typeof(tokens) = 'integer' AND tokens >= 0),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    finished_at INTEGER,
    UNIQUE (run_id, def_id, def_version),
    FOREIGN KEY (def_id, def_version) REFERENCES workflow_def_versions(def_id, version)
);

CREATE TRIGGER IF NOT EXISTS runs_pin_definition
BEFORE UPDATE OF def_id, def_version ON runs
WHEN NEW.def_id <> OLD.def_id OR NEW.def_version <> OLD.def_version
BEGIN
    SELECT RAISE(ABORT, 'run definition version is immutable');
END;

CREATE TABLE IF NOT EXISTS node_runs (
    run_id TEXT NOT NULL,
    def_id TEXT NOT NULL,
    def_version INTEGER NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL DEFAULT 'main',
    attempt INTEGER NOT NULL CHECK (typeof(attempt) = 'integer' AND attempt > 0),
    status TEXT NOT NULL CHECK (status IN (
        'awaiting_continue', 'ready', 'running', 'succeeded', 'failed', 'skipped', 'cancelled'
    )),
    port TEXT,
    input_json TEXT,
    output_json TEXT,
    prompt_override TEXT,
    role_version INTEGER CHECK (role_version IS NULL OR
        (typeof(role_version) = 'integer' AND role_version > 0)),
    thread_id TEXT,
    error TEXT,
    started_at INTEGER,
    finished_at INTEGER,
    PRIMARY KEY (run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, def_id, def_version) REFERENCES runs(run_id, def_id, def_version),
    FOREIGN KEY (def_id, def_version, node_key) REFERENCES workflow_nodes(def_id, version, node_key)
);

CREATE TABLE IF NOT EXISTS edge_traversals (
    run_id TEXT NOT NULL,
    def_id TEXT NOT NULL,
    def_version INTEGER NOT NULL,
    edge_id TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0 CHECK (typeof(count) = 'integer' AND count >= 0),
    PRIMARY KEY (run_id, edge_id, branch_id),
    FOREIGN KEY (run_id, def_id, def_version) REFERENCES runs(run_id, def_id, def_version),
    FOREIGN KEY (def_id, def_version, edge_id) REFERENCES workflow_edges(def_id, version, edge_id)
);
