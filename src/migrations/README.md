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
