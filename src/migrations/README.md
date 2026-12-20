# Schema migrations

Numbered SQL files in this directory are the database schema history.
They are embedded with `include_str!` and applied by `src/migrate.rs`
in version order, each in its own transaction together with its
`schema_migrations(version, applied_at, checksum)` row.

## Rules for authors

1. **Numbered files, never reused.** Name new files
   `NNNN_short_name.sql` with the next unused zero-padded number
   (`0004_…`, `0005_…`). Register the file in `MIGRATIONS` in
   `src/migrate.rs`, in version order. Never reuse or renumber a
   version: shipped databases record the version that was applied.

2. **Never edit an applied migration.** On open, every applied
   version's stored checksum is re-verified against the embedded SQL
   and a mismatch refuses startup. Editing an already-shipped file
   therefore bricks upgrades for existing databases. If a shipped
   migration is wrong, leave it alone and fix the schema forward in a
   new migration.

Migration 0007 stores root and worker prompt text in the database's
default agent profile. Migration 0013 seeds the persisted selection to that
profile. Each agent session captures the selected ID at startup for root and
worker prompts and context measurements. Infinity caches each thread's
resolved configuration until it reloads the thread.

3. **Write idempotent SQL.** A migration must be safe on every shape
   it can meet: a fresh database (which runs all migrations from
   scratch), a database at any earlier version, and a legacy database
   that pre-migration code may already have partially repaired.
   - Prefer `CREATE TABLE IF NOT EXISTS`, `CREATE INDEX IF NOT EXISTS`,
     and guarded data statements (e.g. `UPDATE … WHERE …` conditions
     that no-op once applied) — as in `0001`/`0002`.
   - **`ALTER TABLE … ADD COLUMN` is not allowed in new migrations.**
     SQLite has no `ADD COLUMN IF NOT EXISTS`, so a plain `ADD COLUMN`
     fails anywhere the column already exists. Conditional
     `ADD COLUMN` handling is allowlisted to version 3 only
     (`CONDITIONAL_ADD_COLUMN_VERSIONS` in `src/migrate.rs`, the former
     ad-hoc legacy column additions); a guardrail fails debug-build
     startup and a unit test rejects any other migration containing
     `ADD COLUMN`, telling the author to write idempotent SQL instead.
     To add a column in a new migration, rebuild and copy the table
     (create the new shape, `INSERT INTO … SELECT …`, drop/rename —
     the pattern in `0002`), or add the column to the `CREATE TABLE`
     in `0001` only if `0001` has not shipped yet (see rule 2).
   - Backfills should be unconditional-but-idempotent `UPDATE`s (the
     `0003` style): running them again, or on a database whose rows
     were already repaired, must change nothing.

4. **Add a fixture test for every data-transforming migration.** In
   the `tests` module of `src/migrate.rs`, build the pre-migration
   shape as a fixture (the `legacy_db()` helper is the pattern),
   insert representative rows, run the migrations, and assert the
   rows survive/are transformed as intended — plus a rerun no-op
   check. Schema-only migrations are covered by the fresh-database
   shape assertions; anything that copies, rebuilds, backfills, or
   deletes data needs its own fixture test before it ships.

## Runner behaviour

- Each migration runs in its own transaction with its checksum row;
  a failure rolls that migration back and refuses startup.
- A database newer than the binary knows, or with a tampered
  checksum, refuses startup (no migrating over unknown state).
- The `ADD COLUMN` guardrail is a development aid: debug builds fail
  at startup before touching the database, and unit tests exercise
  the same check. Release builds do not refuse startup over it — a
  slipped-through migration falls back to plain execution — so its
  job is catching new migrations during development, not bricking
  shipped upgrades.

## Upgrading a T02 preview database (PR #39, issue #41)

Only the PR branch had two versions of 0005. Databases through 0004
and fresh installs use the stricter 0005 from `aa7a84a`. For an existing
0005 record, Ember verifies the checksum against that file or the exact
earlier SQL from `c4995be` in `history/c4995be.sql`. The historical file
is used only for verification. Other checksums still stop startup.

Before upgrading a preview database, stop Ember and use SQLite's
`.backup` to create a separate backup. Keep it for rollback because the
preview binaries cannot open version 6. Open a working copy with the new
build. Migration 0006 copies all edges with their original keys, ports,
limits and exhaustion targets, then replaces the table and its indexes
in the same transaction. A constraint failure rolls back the whole step.

If the upgrade stops, inspect the working copy with SQLite.

```sql
SELECT def_id, version, edge_id, typeof(max_traversals) AS storage_type
FROM workflow_edges
WHERE max_traversals IS NOT NULL
  AND (typeof(max_traversals) <> 'integer' OR max_traversals <= 0);
PRAGMA foreign_key_check(workflow_edges);
```

Recover the intended positive integer limit or missing node from the
original graph. Use NULL only for an intentionally unlimited edge.
Retry on the repaired copy and check that `PRAGMA foreign_key_check`
returns no rows before switching to it. For an unknown checksum, keep the
backup and identify the originating build before attempting recovery.
Never edit the migration ledger or drop edges to force an upgrade.
