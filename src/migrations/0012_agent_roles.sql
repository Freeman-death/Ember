-- An archived version remains available to pinned attempts.
CREATE TABLE IF NOT EXISTS agent_roles (
    role TEXT NOT NULL CHECK (length(trim(role)) > 0),
    version INTEGER NOT NULL CHECK (typeof(version) = 'integer' AND version > 0),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
    description TEXT NOT NULL DEFAULT '',
    system_prompt TEXT NOT NULL,
    model TEXT NOT NULL,
    fallback_model TEXT,
    subagent_model TEXT,
    tools_json TEXT NOT NULL CHECK (json_valid(tools_json) AND json_type(tools_json) = 'array'),
    permissions_json TEXT NOT NULL CHECK (json_valid(permissions_json) AND json_type(permissions_json) = 'object'),
    budgets_json TEXT NOT NULL CHECK (json_valid(budgets_json) AND json_type(budgets_json) = 'object'),
    skills_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(skills_json) AND json_type(skills_json) = 'array'),
    evolve INTEGER NOT NULL DEFAULT 0 CHECK (evolve IN (0, 1)),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (role, version)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_roles_active ON agent_roles(role) WHERE status = 'active';

-- Keep foreign keys enabled. Rename the referencing graph together,
-- copy parents first and drop children first within the migration transaction.
ALTER TABLE workflow_holds RENAME TO workflow_holds_0011;
ALTER TABLE workflow_reruns RENAME TO workflow_reruns_0011;
ALTER TABLE branch_tokens RENAME TO branch_tokens_0011;
ALTER TABLE branch_groups RENAME TO branch_groups_0011;
ALTER TABLE node_runs RENAME TO node_runs_0011;
ALTER TABLE thread_scopes RENAME TO thread_scopes_0011;
DROP INDEX idx_branch_tokens_refill;
DROP INDEX idx_thread_scopes_root_thread_id;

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
    role TEXT,
    model_override TEXT,
    CHECK (role IS NULL OR role_version IS NOT NULL),
    FOREIGN KEY (role, role_version) REFERENCES agent_roles(role, version),
    PRIMARY KEY (run_id, node_key, branch_id, attempt),
    FOREIGN KEY (run_id, def_id, def_version) REFERENCES runs(run_id, def_id, def_version),
    FOREIGN KEY (def_id, def_version, node_key) REFERENCES workflow_nodes(def_id, version, node_key)
);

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

CREATE TABLE IF NOT EXISTS thread_scopes (
    thread_id TEXT PRIMARY KEY,
    parent_thread_id TEXT,
    root_thread_id TEXT,
    role TEXT NOT NULL,
    depth INTEGER NOT NULL DEFAULT 0,
    rounds INTEGER NOT NULL DEFAULT 0,
    total_tokens INTEGER NOT NULL DEFAULT 0,
    tool_calls INTEGER NOT NULL DEFAULT 0,
    spawned_at INTEGER NOT NULL DEFAULT 0,
    stopped_reason TEXT,
    agent_role TEXT,
    agent_role_version INTEGER,
    run_id TEXT,
    node_key TEXT,
    branch_id TEXT,
    attempt INTEGER,
    CHECK ((agent_role IS NULL) = (agent_role_version IS NULL)),
    CHECK ((run_id IS NULL AND node_key IS NULL AND branch_id IS NULL AND attempt IS NULL)
        OR (run_id IS NOT NULL AND node_key IS NOT NULL AND branch_id IS NOT NULL
            AND attempt IS NOT NULL AND agent_role IS NOT NULL)),
    FOREIGN KEY (agent_role, agent_role_version) REFERENCES agent_roles(role, version),
    FOREIGN KEY (run_id, node_key, branch_id, attempt)
        REFERENCES node_runs(run_id, node_key, branch_id, attempt)
);
CREATE INDEX IF NOT EXISTS idx_thread_scopes_root_thread_id ON thread_scopes (root_thread_id);

-- SQLite resolves the first matching column in a derived table. The
-- trailing NULL aliases fill absent legacy fields and preserve existing
-- pins if the SQL is replayed outside the normal migration ledger.
INSERT INTO node_runs
SELECT run_id, def_id, def_version, node_key, branch_id, attempt, status, port,
       input_json, output_json, prompt_override, role_version, thread_id, error,
       started_at, finished_at, role, model_override
FROM (SELECT *, NULL AS role, NULL AS model_override FROM node_runs_0011);
INSERT INTO thread_scopes
SELECT thread_id, parent_thread_id, root_thread_id, role, depth, rounds, total_tokens,
       tool_calls, spawned_at, stopped_reason, agent_role, agent_role_version,
       run_id, node_key, branch_id, attempt
FROM (SELECT *, NULL AS agent_role, NULL AS agent_role_version, NULL AS run_id,
             NULL AS node_key, NULL AS branch_id, NULL AS attempt FROM thread_scopes_0011);
INSERT INTO branch_groups SELECT * FROM branch_groups_0011;
INSERT INTO branch_tokens SELECT * FROM branch_tokens_0011;
INSERT INTO workflow_reruns SELECT * FROM workflow_reruns_0011;
INSERT INTO workflow_holds SELECT * FROM workflow_holds_0011;
DROP TABLE workflow_holds_0011;
DROP TABLE workflow_reruns_0011;
DROP TABLE branch_tokens_0011;
DROP TABLE branch_groups_0011;
DROP TABLE thread_scopes_0011;
DROP TABLE node_runs_0011;
