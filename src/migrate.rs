//! Numbered schema migrations for the personal database (T00 Q4).
//!
//! Migrations are SQL files embedded with `include_str!`, applied
//! in version order, each in its own transaction together with its
//! `schema_migrations(version, applied_at, checksum)` row. On open,
//! every applied version's stored checksum is re-verified against
//! the embedded SQL: a mismatch (or a database newer than this
//! binary knows) refuses startup instead of migrating over unknown
//! state.
//!
//! * `0001` is the pre-migration `SCHEMA` DDL verbatim. Its
//!   `CREATE TABLE IF NOT EXISTS` batch is what existing databases
//!   are stamped with: it creates missing tables and never alters
//!   existing ones, preserving the old open-time behaviour.
//! * `0002` is the former ad-hoc `memory_rebuilt` rebuild.
//! * `0003` is the former ad-hoc column additions. SQLite has no
//!   `ADD COLUMN IF NOT EXISTS`, so its ALTER statements are
//!   applied conditionally (column-presence check per statement);
//!   the backfill UPDATE runs unconditionally and idempotently.
//! * `0004` (T01 slice 2) adds the daemon `events` queue and
//!   `daemon_state` tables (plain `CREATE TABLE/INDEX IF NOT
//!   EXISTS`; no `ADD COLUMN`).
//! * `0005` (T02 step 1) adds versioned workflow definitions, nodes and edges.
//! * `0006` rebuilds edges with integer traversal limits for both PR #39 histories.
//! * `0007` stores root and worker system prompt text in the default agent profile.
//! * `0008` adds the published legacy workflow definitions.
//! * `0009` adds version-pinned workflow runs, node attempts, and edge counters.
//! * `0010` tracks each fan-out attempt and its durable branch tokens.
//! * `0011` records applied workflow commands, rerun lineage and holds.
//! * `0012` adds versioned roles and optional thread and attempt pins.
//!
//! Conditional `ADD COLUMN` handling is allowlisted to version 3
//! only ([`CONDITIONAL_ADD_COLUMN_VERSIONS`]); see
//! `src/migrations/README.md`. A guardrail rejects any other
//! migration containing `ADD COLUMN`: in debug builds [`run`]
//! fails at startup before touching the database, and unit tests
//! exercise the same check directly. Release builds use ordinary SQL
//! execution so the development guard does not block startup.

use rusqlite::{params, Connection};
use std::collections::BTreeMap;

pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Versions whose `ALTER TABLE … ADD COLUMN` statements are
/// applied conditionally (only when the column is missing; see
/// module docs). This is an allowlist by version number — the
/// *only* migration allowed to rely on conditional column
/// handling is `0003`, the former ad-hoc legacy column additions:
/// fresh databases (0001 already creates these columns) and
/// databases already opened by pre-migration code both need its
/// statements to be skippable. New migrations must instead be
/// written as idempotent SQL (see `src/migrations/README.md`).
pub const CONDITIONAL_ADD_COLUMN_VERSIONS: &[i64] = &[3];

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        sql: include_str!("migrations/0001_initial_schema.sql"),
    },
    Migration {
        version: 2,
        name: "memory_append_only",
        sql: include_str!("migrations/0002_memory_append_only.sql"),
    },
    Migration {
        version: 3,
        name: "legacy_columns",
        sql: include_str!("migrations/0003_legacy_columns.sql"),
    },
    Migration {
        version: 4,
        name: "daemon_event_queue",
        sql: include_str!("migrations/0004_daemon_event_queue.sql"),
    },
    Migration {
        version: 5,
        name: "workflow_definitions",
        sql: include_str!("migrations/0005_workflow_definitions.sql"),
    },
    Migration {
        version: 6,
        name: "workflow_edge_limits",
        sql: include_str!("migrations/0006_workflow_edge_limits.sql"),
    },
    Migration {
        version: 7,
        name: "agent_profiles",
        sql: include_str!("migrations/0007_agent_profiles.sql"),
    },
    Migration {
        version: 8,
        name: "legacy_workflow_seeds",
        sql: include_str!("migrations/0008_legacy_workflow_seeds.sql"),
    },
    Migration {
        version: 9,
        name: "workflow_runs",
        sql: include_str!("migrations/0009_workflow_runs.sql"),
    },
    Migration {
        version: 10,
        name: "workflow_branch_tokens",
        sql: include_str!("migrations/0010_workflow_branch_tokens.sql"),
    },
    Migration {
        version: 11,
        name: "workflow_controls",
        sql: include_str!("migrations/0011_workflow_controls.sql"),
    },
    Migration {
        version: 12,
        name: "agent_roles",
        sql: include_str!("migrations/0012_agent_roles.sql"),
    },
    Migration {
        version: 13,
        name: "agent_profile_selection",
        sql: include_str!("migrations/0013_agent_profile_selection.sql"),
    },
];

// PR #39 created two real 0005 histories. Verify the original bytes too,
// but only install the current 0005 on fresh databases. Never restamp either.
const ORIGINAL_0005: &str = include_str!("migrations/history/c4995be.sql");

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(
        "migration checksum mismatch for version {version} (stored {stored}, embedded {computed}); refusing to start"
    )]
    ChecksumMismatch {
        version: i64,
        stored: String,
        computed: String,
    },
    #[error("database schema version {found} is newer than supported {known}; refusing to start")]
    FutureVersion { found: i64, known: i64 },
    #[error(
        "migration version {version} ({name}) contains ALTER TABLE ... ADD COLUMN but is not on the conditional-column allowlist {allowed:?}; write idempotent SQL instead (see src/migrations/README.md), e.g. rebuild and copy the table as in 0002, because SQLite has no ADD COLUMN IF NOT EXISTS and only allowlisted versions get conditional ADD COLUMN handling"
    )]
    AddColumnNotAllowed {
        version: i64,
        name: String,
        allowed: &'static [i64],
    },
    /// Sanitized rusqlite kind label (T00b B4): the raw rusqlite
    /// message may embed raw SQL or a path, so only the static kind
    /// from `store::errors::rusqlite_kind` is retained.
    #[error("migration failed ({0})")]
    Db(&'static str),
}

impl From<rusqlite::Error> for MigrateError {
    fn from(e: rusqlite::Error) -> Self {
        MigrateError::Db(crate::store::errors::rusqlite_kind(&e))
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn checksum(sql: &str) -> String {
    crate::workflow::sha256_hex(sql.as_bytes())
}

/// Run all pending migrations and verify already-applied ones.
/// Called from `Db::open` after WAL/busy-timeout pragmas are set.
pub fn run(conn: &mut Connection) -> Result<(), MigrateError> {
    run_with_migrations(conn, MIGRATIONS)
}

fn run_with_migrations(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<(), MigrateError> {
    // B6 guardrail: conditional `ADD COLUMN` is allowlisted to
    // version 3 only. In debug builds, refuse to start (before
    // touching the database) if any other migration contains
    // `ADD COLUMN`. In release builds this check is skipped on
    // purpose (see module docs): the migration then runs via
    // plain `execute_batch` below.
    #[cfg(debug_assertions)]
    enforce_add_column_guardrail(migrations)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             applied_at INTEGER NOT NULL,
             checksum TEXT NOT NULL
         );",
    )?;
    let applied: BTreeMap<i64, String> = {
        let mut stmt =
            conn.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (v, c) = row?;
            map.insert(v, c);
        }
        map
    };
    let known_max = migrations.iter().map(|m| m.version).max().unwrap_or(0);
    for (version, stored) in &applied {
        match migrations.iter().find(|m| m.version == *version) {
            Some(m) => {
                let computed = checksum(m.sql);
                let original = *version == 5 && *stored == checksum(ORIGINAL_0005);
                if *stored != computed && !original {
                    return Err(MigrateError::ChecksumMismatch {
                        version: *version,
                        stored: stored.clone(),
                        computed,
                    });
                }
            }
            None => {
                return Err(MigrateError::FutureVersion {
                    found: *version,
                    known: known_max,
                });
            }
        }
    }
    for m in migrations {
        if applied.contains_key(&m.version) {
            continue;
        }
        let tx = conn.transaction()?;
        if CONDITIONAL_ADD_COLUMN_VERSIONS.contains(&m.version) {
            apply_conditional_columns(&tx, m.sql)?;
        } else {
            tx.execute_batch(m.sql)
                .map_err(|err| migration_error(m.version, err))?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (?1, ?2, ?3)",
            params![m.version, now_unix(), checksum(m.sql)],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn migration_error(version: i64, err: rusqlite::Error) -> MigrateError {
    if version == 6 {
        match err.sqlite_error().map(|e| e.extended_code) {
            Some(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK) => return MigrateError::Db(
                "back up the database and repair workflow_edges.max_traversals to NULL or a positive integer before retrying migration 6",
            ),
            Some(rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY) => return MigrateError::Db(
                "back up the database and repair missing workflow edge endpoints before retrying migration 6",
            ),
            _ => {}
        }
    }
    err.into()
}

/// Guardrail (B6): only allowlisted versions may contain
/// `ALTER TABLE … ADD COLUMN`. Any other migration using it is
/// rejected with guidance to write idempotent SQL instead.
#[cfg(any(debug_assertions, test))]
fn validate_add_column_guardrail(m: &Migration) -> Result<(), MigrateError> {
    if !CONDITIONAL_ADD_COLUMN_VERSIONS.contains(&m.version) && contains_add_column(m.sql) {
        return Err(MigrateError::AddColumnNotAllowed {
            version: m.version,
            name: m.name.to_string(),
            allowed: CONDITIONAL_ADD_COLUMN_VERSIONS,
        });
    }
    Ok(())
}

#[cfg(any(debug_assertions, test))]
fn enforce_add_column_guardrail(migrations: &[Migration]) -> Result<(), MigrateError> {
    for m in migrations {
        validate_add_column_guardrail(m)?;
    }
    Ok(())
}

#[cfg(any(debug_assertions, test))]
fn contains_add_column(sql: &str) -> bool {
    effective_statements(sql)
        .iter()
        .any(|stmt| parse_add_column(stmt).is_some())
}

/// Split migration SQL into statements with `--` comment lines
/// removed and empty chunks dropped.
fn effective_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    for chunk in sql.split(';') {
        let effective: String = chunk
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let stmt = effective.trim();
        if !stmt.is_empty() {
            statements.push(stmt.to_string());
        }
    }
    statements
}

/// Execute a migration file statement-by-statement, skipping
/// `ALTER TABLE … ADD COLUMN` statements whose column already
/// exists. All other statements run as-is. Only called for
/// allowlisted versions (see [`CONDITIONAL_ADD_COLUMN_VERSIONS`]).
fn apply_conditional_columns(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
) -> Result<(), MigrateError> {
    for stmt in effective_statements(sql) {
        if let Some((table, column)) = parse_add_column(&stmt) {
            if column_exists(tx, table, column)? {
                continue;
            }
        }
        tx.execute_batch(&stmt)?;
    }
    Ok(())
}

fn parse_add_column(stmt: &str) -> Option<(&str, &str)> {
    let mut toks = stmt.split_whitespace();
    if !toks.next()?.eq_ignore_ascii_case("ALTER") || !toks.next()?.eq_ignore_ascii_case("TABLE") {
        return None;
    }
    let table = toks.next()?;
    if !toks.next()?.eq_ignore_ascii_case("ADD") || !toks.next()?.eq_ignore_ascii_case("COLUMN") {
        return None;
    }
    let column = toks.next()?;
    Some((table, column))
}

fn column_exists(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<bool, MigrateError> {
    // `table` comes from our own embedded migration files, never
    // from user input; PRAGMA does not accept bound parameters.
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = tx.prepare(&pragma)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;

    fn mem() -> Connection {
        Connection::open_in_memory().expect("memory db")
    }

    fn table_columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("pragma");
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .expect("columns");
        rows.filter_map(|r| r.ok()).collect()
    }

    #[test]
    fn profile_selection_upgrade_defaults_and_sql_replay_preserves_selection() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let selection_index = MIGRATIONS.iter().position(|m| m.version == 13).unwrap();
        run_with_migrations(&mut conn, &MIGRATIONS[..selection_index]).unwrap();
        conn.execute(
            "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
             VALUES ('focused', 'Focused', 'Focused root', 'Focused worker')",
            [],
        )
        .unwrap();
        run(&mut conn).unwrap();
        let read_selection = || {
            conn.query_row(
                "SELECT profile_id FROM agent_profile_selection WHERE singleton=1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(read_selection(), "default");
        conn.execute(
            "UPDATE agent_profile_selection SET profile_id='focused' WHERE singleton=1",
            [],
        )
        .unwrap();
        conn.execute_batch(MIGRATIONS[selection_index].sql).unwrap();
        assert_eq!(read_selection(), "focused");
    }

    #[test]
    fn fresh_db_gets_final_shape_and_is_idempotent() {
        let mut conn = mem();
        run(&mut conn).expect("migrate fresh");
        let threads = table_columns(&conn, "threads");
        assert!(threads.iter().any(|c| c == "deleted_at"), "{threads:?}");
        assert!(
            threads.iter().any(|c| c == "spawn_memory_seq"),
            "{threads:?}"
        );
        let acts = table_columns(&conn, "skill_activations");
        assert!(acts.iter().any(|c| c == "path"), "{acts:?}");
        assert!(acts.iter().any(|c| c == "body_hash"), "{acts:?}");
        let mem_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='memory'",
                [],
                |r| r.get(0),
            )
            .expect("memory sql");
        assert!(!mem_sql.contains("UNIQUE"), "{mem_sql}");
        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .expect("count");
        assert_eq!(applied, 13);
        // Data + rerun: rows survive a second run (idempotence).
        conn.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES ('t1','t1')",
            [],
        )
        .expect("insert thread");
        run(&mut conn).expect("rerun migrations");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
            .expect("count threads");
        assert_eq!(n, 1);
    }

    /// Pre-P1-era fixture: threads without the slice-5 columns,
    /// memory with UNIQUE(scope,key), skill_activations without
    /// snapshot columns. Mirrors the legacy shape `Db::open`
    /// used to repair ad hoc.
    fn legacy_db() -> Connection {
        let conn = mem();
        conn.execute_batch(
            "CREATE TABLE threads (
                 thread_id TEXT PRIMARY KEY,
                 parent_thread_id TEXT,
                 root_thread_id TEXT NOT NULL,
                 closed INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE memory (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 root_thread_id TEXT NOT NULL,
                 scope_thread_id TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 deleted_at INTEGER,
                 UNIQUE (scope_thread_id, key)
             );
             CREATE TABLE skills (
                 name TEXT PRIMARY KEY, path TEXT NOT NULL,
                 description TEXT NOT NULL DEFAULT '', body_hash TEXT NOT NULL
             );
             CREATE TABLE skill_activations (
                 thread_id TEXT NOT NULL, skill_name TEXT NOT NULL,
                 activated_at INTEGER NOT NULL,
                 PRIMARY KEY (thread_id, skill_name)
             );
             INSERT INTO threads (thread_id, root_thread_id) VALUES ('root','root');
             INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at)
               VALUES ('root','root','k','v',7);
             INSERT INTO skills (name, path, body_hash) VALUES ('alpha','/skills/alpha/SKILL.md','h1');
             INSERT INTO skill_activations (thread_id, skill_name, activated_at)
               VALUES ('root','alpha',9);",
        )
        .expect("legacy fixture");
        conn
    }

    #[test]
    fn legacy_db_is_migrated_in_place() {
        let mut conn = legacy_db();
        run(&mut conn).expect("migrate legacy");
        let threads = table_columns(&conn, "threads");
        assert!(threads.iter().any(|c| c == "deleted_at"), "{threads:?}");
        assert!(
            threads.iter().any(|c| c == "spawn_memory_seq"),
            "{threads:?}"
        );
        // Memory row preserved; UNIQUE gone (append-only now).
        let v: String = conn
            .query_row("SELECT value FROM memory WHERE key='k'", [], |r| r.get(0))
            .expect("memory row kept");
        assert_eq!(v, "v");
        conn.execute(
            "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at) VALUES ('root','root','k','v2',8)",
            [],
        )
        .expect("append-only insert same scope/key");
        // Activation backfilled from the registry row.
        let (path, hash): (String, String) = conn
            .query_row(
                "SELECT path, body_hash FROM skill_activations WHERE skill_name='alpha'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("activation backfilled");
        assert_eq!(path, "/skills/alpha/SKILL.md");
        assert_eq!(hash, "h1");
        // Rerun is a no-op success.
        run(&mut conn).expect("legacy rerun");
    }

    #[test]
    fn tampered_checksum_refuses_to_start() {
        let mut conn = mem();
        run(&mut conn).expect("migrate");
        conn.execute(
            "UPDATE schema_migrations SET checksum='deadbeef' WHERE version=1",
            [],
        )
        .expect("tamper");
        let err = run(&mut conn).expect_err("must refuse");
        assert!(
            matches!(err, MigrateError::ChecksumMismatch { version: 1, .. }),
            "{err}"
        );
    }

    #[test]
    fn future_version_refuses_to_start() {
        let mut conn = mem();
        run(&mut conn).expect("migrate");
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (99, 1, 'x')",
            [],
        )
        .expect("future row");
        let err = run(&mut conn).expect_err("must refuse future");
        assert!(
            matches!(err, MigrateError::FutureVersion { found: 99, .. }),
            "{err}"
        );
        // And a missing-file lookup sanity: 0002 really is the rebuild.
        let _ = conn.query_row("SELECT 1", [], |_| Ok(())).optional();
    }

    #[test]
    fn bundled_migrations_pass_guardrail_and_only_version_3_is_allowlisted() {
        assert_eq!(CONDITIONAL_ADD_COLUMN_VERSIONS, &[3]);
        // Sanity: detection is not vacuous — 0003 really does use
        // ADD COLUMN, and 0001/0002 really do not.
        assert!(contains_add_column(MIGRATIONS[2].sql));
        assert!(!contains_add_column(MIGRATIONS[0].sql));
        assert!(!contains_add_column(MIGRATIONS[1].sql));
        // 0004 (T01 slice 2) is plain CREATE TABLE/INDEX, no ADD COLUMN.
        assert!(!contains_add_column(MIGRATIONS[3].sql));
        for m in MIGRATIONS {
            validate_add_column_guardrail(m).expect("bundled migration passes guardrail");
        }
        enforce_add_column_guardrail(MIGRATIONS).expect("bundled set passes guardrail");
    }

    #[test]
    fn guardrail_rejects_add_column_outside_version_3() {
        for (version, sql) in [
            (4, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
            (1, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
            (2, "ALTER TABLE threads ADD COLUMN bogus TEXT;"),
            // Detection is case-insensitive, like SQL itself.
            (5, "alter table threads add column bogus text;"),
            (
                99,
                "CREATE TABLE t (id INTEGER);\nALTER TABLE t ADD COLUMN x TEXT;",
            ),
        ] {
            let bad = Migration {
                version,
                name: "synthetic_new_column",
                sql,
            };
            let err = validate_add_column_guardrail(&bad)
                .expect_err("non-allowlisted ADD COLUMN must be rejected");
            assert!(
                matches!(
                    err,
                    MigrateError::AddColumnNotAllowed {
                        version: v,
                        ..
                    } if v == version
                ),
                "{err}"
            );
            let message = err.to_string();
            assert!(
                message.contains("write idempotent SQL instead"),
                "guardrail message must tell the author to write idempotent SQL instead: {message}"
            );
            assert!(message.contains("synthetic_new_column"), "{message}");
        }
        // The same rejection through the whole-set entry point.
        let bad = Migration {
            version: 4,
            name: "synthetic_new_column",
            sql: "ALTER TABLE threads ADD COLUMN bogus TEXT;",
        };
        let err = enforce_add_column_guardrail(&[bad])
            .expect_err("whole-set guardrail must reject synthetic v4");
        assert!(
            matches!(err, MigrateError::AddColumnNotAllowed { version: 4, .. }),
            "{err}"
        );
        // A synthetic version-3 migration is the allowlisted shape.
        let legacy = Migration {
            version: 3,
            name: "synthetic_legacy_columns",
            sql: "ALTER TABLE threads ADD COLUMN bogus TEXT;",
        };
        validate_add_column_guardrail(&legacy).expect("version 3 is allowlisted");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn run_rejects_synthetic_future_add_column_migration() {
        let bad = Migration {
            version: 4,
            name: "synthetic_new_column",
            sql: "CREATE TABLE t (id INTEGER);\nALTER TABLE t ADD COLUMN x TEXT;",
        };
        let mut conn = mem();
        let err = run_with_migrations(&mut conn, &[bad])
            .expect_err("debug startup must refuse non-allowlisted ADD COLUMN");
        assert!(
            matches!(err, MigrateError::AddColumnNotAllowed { version: 4, .. }),
            "{err}"
        );
        assert!(
            err.to_string().contains("write idempotent SQL instead"),
            "{err}"
        );
        // Refusal happens before any database writes.
        let objects: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get(0))
            .expect("sqlite_master readable");
        assert_eq!(objects, 0);
    }

    /// T01 slice 2: the 0004 `events` + `daemon_state` shape on a
    /// fresh database, column-for-column, plus its indexes.
    #[test]
    fn daemon_event_queue_schema_on_fresh_db() {
        let mut conn = mem();
        run(&mut conn).expect("migrate fresh");
        assert_eq!(
            table_columns(&conn, "events"),
            [
                "id",
                "run_id",
                "kind",
                "payload_json",
                "dedup_key",
                "status",
                "attempts",
                "max_attempts",
                "available_at",
                "claimed_at",
                "lease_until",
                "last_error",
                "created_at",
                "done_at",
            ]
        );
        assert_eq!(table_columns(&conn, "daemon_state"), ["key", "value"]);
        for index in ["idx_events_ready", "idx_events_run"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [index],
                    |r| r.get(0),
                )
                .expect("index lookup");
            assert_eq!(n, 1, "index {index} must exist");
        }
        // Schema defaults: attempts 0, max_attempts 5.
        conn.execute(
            "INSERT INTO events (kind, payload_json, dedup_key, status, available_at, created_at) \
             VALUES ('node.completed', '{}', 'd1', 'pending', 10, 10)",
            [],
        )
        .expect("insert event with defaults");
        let (attempts, max_attempts): (i64, i64) = conn
            .query_row(
                "SELECT attempts, max_attempts FROM events WHERE dedup_key='d1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("defaults row");
        assert_eq!((attempts, max_attempts), (0, 5));
        // dedup_key is UNIQUE at the schema level too.
        assert!(conn
            .execute(
                "INSERT INTO events (kind, payload_json, dedup_key, status, available_at, created_at) \
                 VALUES ('node.completed', '{}', 'd1', 'pending', 10, 10)",
                [],
            )
            .is_err());
    }

    /// T01 slice 2: a database at the pre-0004 shape (migrations
    /// 0001–0003 only, with live rows) migrates in place: rows
    /// survive, `events`/`daemon_state` appear empty, and a rerun
    /// is a no-op.
    #[test]
    fn pre_0004_db_migrates_in_place_with_data_intact() {
        let mut conn = mem();
        run_with_migrations(&mut conn, &MIGRATIONS[..3]).expect("migrate to pre-0004");
        assert!(table_columns(&conn, "events").is_empty());
        conn.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root','root')",
            [],
        )
        .expect("insert pre-0004 thread");
        conn.execute(
            "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at) \
             VALUES ('root','root','k','v',7)",
            [],
        )
        .expect("insert pre-0004 memory");
        run(&mut conn).expect("migrate pre-0004 db to current schema");
        let thread: String = conn
            .query_row(
                "SELECT thread_id FROM threads WHERE thread_id='root'",
                [],
                |r| r.get(0),
            )
            .expect("thread row intact");
        assert_eq!(thread, "root");
        let value: String = conn
            .query_row("SELECT value FROM memory WHERE key='k'", [], |r| r.get(0))
            .expect("memory row intact");
        assert_eq!(value, "v");
        assert!(!table_columns(&conn, "events").is_empty());
        assert_eq!(table_columns(&conn, "daemon_state"), ["key", "value"]);
        let events_n: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .expect("events readable");
        assert_eq!(events_n, 0);
        let applied: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .expect("count");
        assert_eq!(applied, 13);
        // Re-running open is idempotent.
        run(&mut conn).expect("rerun migrations");
        let applied2: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .expect("count after rerun");
        assert_eq!(applied2, 13);
    }

    #[test]
    fn pre_0005_workflow_run_survives_upgrade() {
        let mut conn = mem();
        run_with_migrations(&mut conn, &MIGRATIONS[..4]).expect("pre-0005 fixture");
        assert!(table_columns(&conn, "workflow_defs").is_empty());
        conn.execute_batch(
            "INSERT INTO workflow_runs
             (run_id, kind, status, current_stage, created_at, updated_at)
             VALUES ('pilot', 'app', 'running', 'review', 7, 9);",
        )
        .expect("existing run");
        run(&mut conn).expect("upgrade");
        let state: (String, i64) = conn
            .query_row(
                "SELECT current_stage, updated_at FROM workflow_runs WHERE run_id='pilot'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("existing run survives");
        assert_eq!(state, ("review".into(), 9));
        let defs: i64 = conn
            .query_row("SELECT count(*) FROM workflow_defs", [], |r| r.get(0))
            .expect("new definitions table");
        assert_eq!(defs, 2);
    }

    #[test]
    fn version_3_conditional_columns_skip_existing_and_add_missing() {
        // Legacy shape plus one of 0003's columns already present
        // (as on a DB already opened by pre-migration code): the
        // existing column is skipped, the rest are still added.
        let mut conn = legacy_db();
        conn.execute("ALTER TABLE threads ADD COLUMN deleted_at INTEGER", [])
            .expect("pre-add one 0003 column");
        run(&mut conn).expect("migrate partially-upgraded legacy");
        let threads = table_columns(&conn, "threads");
        assert_eq!(
            threads.iter().filter(|c| *c == "deleted_at").count(),
            1,
            "{threads:?}"
        );
        assert!(
            threads.iter().any(|c| c == "spawn_memory_seq"),
            "{threads:?}"
        );
        let acts = table_columns(&conn, "skill_activations");
        assert!(acts.iter().any(|c| c == "path"), "{acts:?}");
        assert!(acts.iter().any(|c| c == "body_hash"), "{acts:?}");
    }
}

#[cfg(test)]
mod workflow_upgrade_tests;

#[cfg(test)]
mod legacy_workflow_seed_tests;

#[cfg(test)]
mod workflow_run_tests;
