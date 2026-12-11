CREATE TABLE IF NOT EXISTS threads (
    thread_id TEXT PRIMARY KEY,
    parent_thread_id TEXT,
    root_thread_id TEXT NOT NULL,
    spawn_message_order INTEGER,
    spawn_tool_call_id TEXT,
    closed INTEGER NOT NULL DEFAULT 0,
    is_subscription INTEGER NOT NULL DEFAULT 0,
    is_compaction INTEGER NOT NULL DEFAULT 0,
    fresh_context INTEGER NOT NULL DEFAULT 0,
    deleted_at INTEGER,
    spawn_memory_seq INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS messages (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    dedup_id TEXT NOT NULL,
    message_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE TABLE IF NOT EXISTS message_usage (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    model TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens INTEGER,
    cost_usd REAL,
    created_at REAL NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE INDEX IF NOT EXISTS idx_message_usage_model ON message_usage (model, created_at);
CREATE INDEX IF NOT EXISTS idx_message_usage_created ON message_usage (created_at);
CREATE TABLE IF NOT EXISTS compactions (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    up_to_order INTEGER NOT NULL,
    summary TEXT NOT NULL,
    PRIMARY KEY (thread_id, ord)
);
CREATE TABLE IF NOT EXISTS processed_ids (
    thread_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, message_id)
);
CREATE TABLE IF NOT EXISTS metadata (
    root_thread_id TEXT PRIMARY KEY,
    value_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS subscriptions (
    thread_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    PRIMARY KEY (thread_id, tool_call_id)
);
CREATE TABLE IF NOT EXISTS pending_choices (
    thread_id TEXT NOT NULL,
    choice_id TEXT NOT NULL,
    choice_json TEXT NOT NULL,
    PRIMARY KEY (thread_id, choice_id)
);
CREATE TABLE IF NOT EXISTS jobs (
    thread_id TEXT NOT NULL,
    tool_call_id TEXT NOT NULL,
    provider_call_id TEXT,
    name TEXT NOT NULL,
    args_json TEXT NOT NULL,
    status TEXT NOT NULL,
    result_text TEXT,
    error_text TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    delivered_at INTEGER,
    worker_pid INTEGER,
    executions INTEGER NOT NULL DEFAULT 0,
    label TEXT NOT NULL DEFAULT '',
    seconds INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (thread_id, tool_call_id)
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
    stopped_reason TEXT
);
CREATE INDEX IF NOT EXISTS idx_thread_scopes_root_thread_id ON thread_scopes (root_thread_id);
CREATE TABLE IF NOT EXISTS memory (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_thread_id TEXT NOT NULL,
    scope_thread_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_memory_root_thread_id ON memory (root_thread_id);
CREATE TABLE IF NOT EXISTS skills (
    name TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    body_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS skill_activations (
    thread_id TEXT NOT NULL,
    skill_name TEXT NOT NULL,
    activated_at INTEGER NOT NULL,
    path TEXT NOT NULL DEFAULT '',
    body_hash TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (thread_id, skill_name)
);
CREATE TABLE IF NOT EXISTS workflow_runs (
    run_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL DEFAULT '',
    template_version INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    current_stage TEXT NOT NULL,
    artifact_revision TEXT,
    artifact_manifest_json TEXT,
    artifact_source TEXT,
    artifact_snapshot TEXT,
    rework_attempts INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_stages (
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    ordinal INTEGER NOT NULL DEFAULT 0,
    template_version INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, stage_key)
);
CREATE TABLE IF NOT EXISTS workflow_evidence (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    actor TEXT NOT NULL DEFAULT '',
    command TEXT NOT NULL DEFAULT '',
    exit_code INTEGER,
    log_path TEXT,
    log_hash TEXT,
    summary TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_evidence_run_id ON workflow_evidence (run_id);
CREATE TABLE IF NOT EXISTS workflow_approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL DEFAULT 'approve',
    action TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    approver TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_approvals_run_action ON workflow_approvals (run_id, action);
CREATE TABLE IF NOT EXISTS workflow_rework (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    stage_key TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    evidence_id INTEGER,
    created_at INTEGER NOT NULL,
    UNIQUE (run_id, attempt)
);
CREATE TABLE IF NOT EXISTS staging_deployments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    environment TEXT NOT NULL DEFAULT 'staging',
    revision_hash TEXT NOT NULL,
    staging_path TEXT NOT NULL,
    verified_hash TEXT,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_staging_deployments_run_id ON staging_deployments (run_id);
CREATE TABLE IF NOT EXISTS workflow_external_actions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL,
    action TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    approval_id INTEGER NOT NULL,
    external_effect INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_workflow_external_run_id ON workflow_external_actions (run_id);
