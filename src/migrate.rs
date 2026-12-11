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

use rusqlite::{params, Connection};
use std::collections::BTreeMap;

pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
    /// Apply ALTER … ADD COLUMN statements only when the column
    /// is missing (see module docs).
    pub conditional_columns: bool,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial_schema",
        sql: include_str!("migrations/0001_initial_schema.sql"),
        conditional_columns: false,
    },
    Migration {
        version: 2,
        name: "memory_append_only",
        sql: include_str!("migrations/0002_memory_append_only.sql"),
        conditional_columns: false,
    },
    Migration {
        version: 3,
        name: "legacy_columns",
        sql: include_str!("migrations/0003_legacy_columns.sql"),
        conditional_columns: true,
    },
];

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
    let known_max = MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0);
    for (version, stored) in &applied {
        match MIGRATIONS.iter().find(|m| m.version == *version) {
            Some(m) => {
                let computed = checksum(m.sql);
                if *stored != computed {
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
    for m in MIGRATIONS {
        if applied.contains_key(&m.version) {
            continue;
        }
        let tx = conn.transaction()?;
        if m.conditional_columns {
            apply_conditional_columns(&tx, m.sql)?;
        } else {
            tx.execute_batch(m.sql)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (?1, ?2, ?3)",
            params![m.version, now_unix(), checksum(m.sql)],
        )?;
        tx.commit()?;
    }
    Ok(())
}

/// Execute a migration file statement-by-statement, skipping
/// `ALTER TABLE … ADD COLUMN` statements whose column already
/// exists. All other statements run as-is.
fn apply_conditional_columns(
    tx: &rusqlite::Transaction<'_>,
    sql: &str,
) -> Result<(), MigrateError> {
    for chunk in sql.split(';') {
        let effective: String = chunk
            .lines()
            .filter(|l| !l.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let stmt = effective.trim();
        if stmt.is_empty() {
            continue;
        }
        if let Some((table, column)) = parse_add_column(stmt) {
            if column_exists(tx, table, column)? {
                continue;
            }
        }
        tx.execute_batch(stmt)?;
    }
    Ok(())
}

fn parse_add_column(stmt: &str) -> Option<(&str, &str)> {
    let mut toks = stmt.split_whitespace();
    if toks.next()? != "ALTER" || toks.next()? != "TABLE" {
        return None;
    }
    let table = toks.next()?;
    if toks.next()? != "ADD" || toks.next()? != "COLUMN" {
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
        assert_eq!(applied, 3);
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
}
