-- Migration 0003 (T00 Q4): columns added after the P0 schema.
--   * threads.deleted_at (tombstones) and threads.spawn_memory_seq
--     (spawn cutoff), missing on pre-P1 databases.
--   * skill_activations.path/body_hash snapshots, so an activation
--     binds the exact body approved at activation time, not
--     whatever the registry later points the name at.
-- The ALTER statements are applied conditionally by the runner
-- (SQLite has no ADD COLUMN IF NOT EXISTS): an ALTER whose column
-- already exists (fresh DBs from 0001, or DBs already opened by
-- pre-migration code) is skipped. The backfill UPDATE is
-- unconditional and idempotent (best available identity for
-- pre-snapshot activations: the registry row at migration time).
ALTER TABLE threads ADD COLUMN deleted_at INTEGER;
ALTER TABLE threads ADD COLUMN spawn_memory_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE skill_activations ADD COLUMN path TEXT NOT NULL DEFAULT '';
ALTER TABLE skill_activations ADD COLUMN body_hash TEXT NOT NULL DEFAULT '';
UPDATE skill_activations SET path=(SELECT path FROM skills WHERE skills.name=skill_activations.skill_name), body_hash=(SELECT body_hash FROM skills WHERE skills.name=skill_activations.skill_name) WHERE body_hash='' AND EXISTS (SELECT 1 FROM skills WHERE skills.name=skill_activations.skill_name);
