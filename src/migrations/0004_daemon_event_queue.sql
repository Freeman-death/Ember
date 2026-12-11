-- Migration 0004 (T01 slice 2): durable daemon event queue.
-- All timestamp columns are unix epoch seconds, matching the existing
-- store convention (`store::now_unix`): available_at, claimed_at,
-- lease_until, created_at, done_at.
-- `run_id` is deliberately a plain TEXT column with no foreign key:
-- the `runs` table is T03; T01 ships the column only (NULL means a
-- global/system event). `claimed_at` is set together with
-- `lease_until` on claim (T01 D4: leases, not locks).
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    dedup_key TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 5,
    available_at INTEGER NOT NULL,
    claimed_at INTEGER,
    lease_until INTEGER,
    last_error TEXT,
    created_at INTEGER NOT NULL,
    done_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_events_ready ON events (status, available_at);
CREATE INDEX IF NOT EXISTS idx_events_run ON events (run_id, status);
CREATE TABLE IF NOT EXISTS daemon_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
