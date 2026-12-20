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
//! * `0013` persists the selected agent profile.
//! * `0014`–`0016` track workflow jobs, approvals and dispatch indexes.
//! * `0017` projects legacy runs and binds evidence to graph attempts.
//! * `0018` tracks snapshot generations without rewriting decision history.
//! * `0019` persists thread, message, brief and artifact trust.
//! * `0020` fences event acknowledgements by claim generation.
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
    Migration {
        version: 14,
        name: "workflow_agent_jobs",
        sql: include_str!("migrations/0014_workflow_agent_jobs.sql"),
    },
    Migration {
        version: 15,
        name: "workflow_approvals",
        sql: include_str!("migrations/0015_workflow_approvals.sql"),
    },
    Migration {
        version: 16,
        name: "agent_dispatch_indexes",
        sql: include_str!("migrations/0016_agent_dispatch_indexes.sql"),
    },
    Migration {
        version: 17,
        name: "graph_evidence",
        sql: include_str!("migrations/0017_graph_evidence.sql"),
    },
    Migration {
        version: 18,
        name: "artifact_epochs",
        sql: include_str!("migrations/0018_artifact_epochs.sql"),
    },
    Migration {
        version: 19,
        name: "context_trust",
        sql: include_str!("migrations/0019_context_trust.sql"),
    },
    Migration {
        version: 20,
        name: "event_claim_generations",
        sql: include_str!("migrations/0020_event_claim_generations.sql"),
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
        apply_pending(&tx, m)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (?1, ?2, ?3)",
            params![m.version, now_unix(), checksum(m.sql)],
        )?;
        tx.commit()?;
    }
    Ok(())
}

fn apply_pending(tx: &rusqlite::Transaction<'_>, m: &Migration) -> Result<(), MigrateError> {
    if m.version == 17 {
        for kind in ["app", "service"] {
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE kind=?1)",
                [kind],
                |r| r.get::<_, bool>(0),
            )? {
                ensure_legacy_seed(tx, kind)?;
            }
        }
    }
    if CONDITIONAL_ADD_COLUMN_VERSIONS.contains(&m.version) {
        apply_conditional_columns(tx, m.sql)?;
    } else if m.version == 12 && role_tables_already_rebuilt(tx)? {
        tx.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_roles_active
            ON agent_roles(role) WHERE status = 'active';
            CREATE INDEX IF NOT EXISTS idx_branch_tokens_refill ON branch_tokens(group_id,status,ordinal);
            CREATE INDEX IF NOT EXISTS idx_thread_scopes_root_thread_id ON thread_scopes(root_thread_id);")?;
    } else if m.version == 6 && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='edge_traversals')",
        [], |row| row.get::<_, bool>(0))? {
        // Replaying 0006 on an unstamped modern DB replaces the referenced
        // parent table. Hold its children in the same migration transaction
        // and recheck every foreign key when restoring them.
        tx.execute_batch("CREATE TEMP TABLE preserved_traversals AS SELECT * FROM edge_traversals;
            DELETE FROM edge_traversals;")?;
        tx.execute_batch(m.sql).map_err(|e| migration_error(m.version, e))?;
        tx.execute_batch("INSERT INTO edge_traversals SELECT * FROM temp.preserved_traversals;
            DROP TABLE temp.preserved_traversals;")?;
    } else {
        tx.execute_batch(m.sql).map_err(|err| migration_error(m.version, err))?;
    }
    Ok(())
}

/// An unstamped legacy repair can encounter a database already containing
/// the 0012 schema. Renaming those parents again would retarget later foreign
/// keys and views to the temporary tables that 0012 subsequently drops.
fn role_tables_already_rebuilt(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='workflow_agent_jobs')
         AND EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='agent_roles')
         AND (SELECT count(*) FROM pragma_table_info('node_runs')
              WHERE name IN ('role','model_override'))=2
         AND (SELECT count(*) FROM pragma_table_info('thread_scopes')
              WHERE name IN ('agent_role','agent_role_version','run_id','node_key','branch_id','attempt'))=6
         AND EXISTS(SELECT 1 FROM pragma_foreign_key_list('node_runs') WHERE [table]='agent_roles')
         AND EXISTS(SELECT 1 FROM pragma_foreign_key_list('thread_scopes') WHERE [table]='node_runs')",
        [], |row| row.get(0))
}

/// Migration 0008 deliberately leaves user-owned names alone. Create an
/// alternative only when a P2 run needs one. Reuse the exact seed graph with
/// a different ID and its canonical checksum. No user input enters the SQL.
pub(crate) fn ensure_legacy_seed(conn: &Connection, kind: &str) -> rusqlite::Result<()> {
    let (name, fallback, digest, alternate) = match kind {
        "app" => (
            "legacy-app",
            "ember-p2-app",
            "4501b2f0496ae470fab926d0a513706cf968f0733f13bac7058715fab447801f",
            "6abeeca425775d5f6e0c14f40d456e839c4d10bda2bc0280f16181b4a7f7bab2",
        ),
        "service" => (
            "legacy-service",
            "ember-p2-service",
            "02e454be2312a642d8609415df80d4bf6872b544a8d8f0ebe1d164f08d598ae5",
            "e433643ef04119adcdc1664f6a1b5368d60477b54449d924e9ad457a3f0733c3",
        ),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let available: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workflow_def_versions
        WHERE version=1 AND status IN ('published','archived')
        AND ((def_id=?1 AND checksum=?2) OR (def_id=?3 AND checksum=?4)))",
        [name, digest, fallback, alternate],
        |row| row.get(0),
    )?;
    if !available {
        let sql = include_str!("migrations/0008_legacy_workflow_seeds.sql")
            .replace(name, fallback)
            .replace(digest, alternate);
        conn.execute_batch(&sql)?;
    }
    Ok(())
}

fn migration_error(version: i64, err: rusqlite::Error) -> MigrateError {
    if version == 17 && err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
        return MigrateError::Db(
            "back up the database and check legacy workflow seeds, run ID collisions, stage and evidence references before retrying migration 17",
        );
    }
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
mod tests;

#[cfg(test)]
mod workflow_upgrade_tests;

#[cfg(test)]
mod legacy_workflow_seed_tests;

#[cfg(test)]
mod workflow_run_tests;
