-- Migration 0002 (T00 Q4): memory becomes append-only.
-- Pre-repair databases had UNIQUE(scope_thread_id, key) with
-- update-in-place, which let post-spawn updates leak past the spawn
-- cutoff. Rebuild without the UNIQUE constraint; each upsert is a
-- fresh row and recall picks the newest row per key at/under cutoff.
-- Verbatim from the former ad-hoc block in `Db::open`. Runs
-- unconditionally: on a fresh DB (0001 just created the new shape)
-- the rebuild is a harmless empty copy; on a legacy DB it removes
-- the UNIQUE constraint while preserving every row.
CREATE TABLE memory_rebuilt (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_thread_id TEXT NOT NULL,
    scope_thread_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    deleted_at INTEGER
 );
 INSERT INTO memory_rebuilt (id, root_thread_id, scope_thread_id, key, value, created_at, deleted_at)
   SELECT id, root_thread_id, scope_thread_id, key, value, created_at, deleted_at FROM memory;
 DROP TABLE memory;
 ALTER TABLE memory_rebuilt RENAME TO memory;
 CREATE INDEX idx_memory_root_thread_id ON memory (root_thread_id);
