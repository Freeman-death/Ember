CREATE TABLE IF NOT EXISTS thread_trust (
    thread_id TEXT PRIMARY KEY NOT NULL,
    tainted INTEGER NOT NULL CHECK (tainted IN (0,1)),
    reason TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS message_trust (
    thread_id TEXT NOT NULL,
    ord INTEGER NOT NULL,
    source TEXT NOT NULL CHECK(source IN ('owner','workflow','local_tool','external_untrusted')),
    call_id TEXT,
    produces_untrusted INTEGER CHECK(produces_untrusted IN (0,1)),
    PRIMARY KEY(thread_id,ord)
);
CREATE INDEX IF NOT EXISTS message_trust_calls ON message_trust(thread_id,call_id)
    WHERE call_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS brief_trust (
    run_id TEXT NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    tainted INTEGER NOT NULL CHECK (tainted IN (0,1)),
    PRIMARY KEY(run_id,node_key,branch_id,attempt)
);

CREATE TABLE IF NOT EXISTS artifact_trust (
    run_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    tainted INTEGER NOT NULL CHECK (tainted IN (0,1)),
    PRIMARY KEY(run_id,generation)
);

-- Pre-upgrade tool returns lack provenance. Keep them untrusted on resume.
INSERT OR IGNORE INTO thread_trust(thread_id,tainted,reason,updated_at)
SELECT DISTINCT thread_id,1,'pre-upgrade tool or subscription output',unixepoch()
FROM messages WHERE CASE WHEN json_valid(message_json)
    THEN json_extract(message_json,'$.kind') IN ('tool_result','subscription_event')
    ELSE 1 END;
