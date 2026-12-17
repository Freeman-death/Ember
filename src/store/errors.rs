//! Typed SQLite store errors (T00b B4; formerly a String wrapper
//! in store.rs).
//!
//! `Display` is the user/model-visible text at store boundaries, so it
//! never embeds the underlying rusqlite/serde error message: those can
//! carry raw SQL (`SqlInputError`), parameter/column names, file paths,
//! or stored values. The underlying error is classified into a static
//! kind label at conversion time and dropped; variants carry only
//! static operation/kind labels plus structured ids
//! (thread/root/skill names, migration versions).

#[derive(Debug, Clone, thiserror::Error)]
pub enum SqliteStoreError {
    #[error("sqlite store: cannot open database ({kind})")]
    Open { kind: &'static str },
    #[error("sqlite store: cannot create database directory ({kind})")]
    CreateDir { kind: &'static str },
    #[error("sqlite store: database mutex poisoned")]
    LockPoisoned,
    #[error("sqlite store: migration {version} checksum mismatch; refusing to start")]
    MigrationChecksumMismatch { version: i64 },
    #[error(
        "sqlite store: database schema version {found} is newer than supported {known}; refusing to start"
    )]
    MigrationFutureVersion { found: i64, known: i64 },
    #[error(
        "sqlite store: migration {version} contains ALTER TABLE ... ADD COLUMN but is not on the conditional-column allowlist {allowed:?}; write idempotent SQL instead (see src/migrations/README.md), refusing to start"
    )]
    AddColumnNotAllowed {
        version: i64,
        allowed: &'static [i64],
    },
    #[error("sqlite store: database migration failed ({kind})")]
    MigrationFailed { kind: &'static str },
    #[error("sqlite store: {operation} failed ({kind})")]
    Database {
        operation: &'static str,
        kind: &'static str,
    },
    #[error("sqlite store: data serialization failed ({kind})")]
    Serialization { kind: &'static str },
    #[error(
        "sqlite store: depth limit exceeded: child depth {depth} exceeds max_depth={max_depth}"
    )]
    DepthLimit { depth: i64, max_depth: usize },
    #[error(
        "sqlite store: concurrency limit exceeded: max_concurrent={max_concurrent} open children already exist for root {root_thread_id}"
    )]
    ConcurrencyLimit {
        max_concurrent: usize,
        root_thread_id: String,
    },
    #[error("sqlite store: cannot activate unknown skill '{skill_name}'")]
    UnknownSkill { skill_name: String },
    #[error("sqlite store: agent profile is unavailable")]
    AgentProfileUnavailable,
    #[error("Profile changed elsewhere. Esc to cancel, then reopen before editing.")]
    ProfileConflict,
    #[error("profile ID already exists or the default worker preamble is unavailable")]
    ProfileCreationFailed,
    #[error("response exceeds the maximum size")]
    ResponseTooLarge,
    #[error("sqlite store: bad flag column")]
    BadFlagColumn,
}

/// Classify a rusqlite error into a static kind label. The error's own
/// message is deliberately not retained: several rusqlite variants
/// embed the raw SQL text, parameter/column names, or a file path.
pub(crate) fn rusqlite_kind(e: &rusqlite::Error) -> &'static str {
    match e {
        rusqlite::Error::SqliteFailure(err, _) => match err.code {
            rusqlite::ffi::ErrorCode::ConstraintViolation => "constraint violation",
            rusqlite::ffi::ErrorCode::DatabaseBusy => "database busy",
            rusqlite::ffi::ErrorCode::DatabaseLocked => "database locked",
            rusqlite::ffi::ErrorCode::ReadOnly => "read-only database",
            rusqlite::ffi::ErrorCode::CannotOpen => "cannot open database",
            rusqlite::ffi::ErrorCode::NotFound => "database not found",
            rusqlite::ffi::ErrorCode::DatabaseCorrupt => "database corrupt",
            rusqlite::ffi::ErrorCode::NotADatabase => "not a database",
            rusqlite::ffi::ErrorCode::SystemIoFailure => "database i/o error",
            rusqlite::ffi::ErrorCode::DiskFull => "disk full",
            rusqlite::ffi::ErrorCode::PermissionDenied => "permission denied",
            _ => "database error",
        },
        rusqlite::Error::QueryReturnedNoRows => "no rows",
        rusqlite::Error::QueryReturnedMoreThanOneRow => "multiple rows",
        rusqlite::Error::InvalidColumnIndex(_) => "invalid column index",
        rusqlite::Error::InvalidColumnName(_) => "invalid column name",
        rusqlite::Error::InvalidParameterName(_) => "invalid parameter name",
        rusqlite::Error::InvalidPath(_) => "invalid path",
        rusqlite::Error::FromSqlConversionFailure(..) => "value conversion failure",
        rusqlite::Error::ToSqlConversionFailure(_) => "value conversion failure",
        rusqlite::Error::IntegralValueOutOfRange(..) => "value out of range",
        rusqlite::Error::Utf8Error(..) => "invalid utf-8",
        rusqlite::Error::NulError(_) => "embedded nul",
        rusqlite::Error::SqliteSingleThreadedMode => "single-threaded mode",
        rusqlite::Error::ExecuteReturnedResults => "execute returned results",
        rusqlite::Error::StatementChangedRows(_) => "statement changed rows",
        _ => "database error",
    }
}

pub(crate) fn serde_kind(e: &serde_json::Error) -> &'static str {
    if e.is_syntax() {
        "syntax error"
    } else if e.is_data() {
        "data mismatch"
    } else if e.is_eof() {
        "unexpected end of data"
    } else if e.is_io() {
        "i/o error"
    } else {
        "serialization error"
    }
}

/// Static kind label for an `io::Error`, dropping its message (which
/// may embed a path chosen by the failing call site).
pub(crate) fn io_kind(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "not found",
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::AlreadyExists => "already exists",
        std::io::ErrorKind::InvalidInput => "invalid input",
        std::io::ErrorKind::UnexpectedEof => "unexpected end of file",
        std::io::ErrorKind::TimedOut => "timed out",
        std::io::ErrorKind::Interrupted => "interrupted",
        _ => "i/o error",
    }
}

impl From<rusqlite::Error> for SqliteStoreError {
    fn from(e: rusqlite::Error) -> Self {
        SqliteStoreError::Database {
            operation: "database operation",
            kind: rusqlite_kind(&e),
        }
    }
}

impl From<serde_json::Error> for SqliteStoreError {
    fn from(e: serde_json::Error) -> Self {
        SqliteStoreError::Serialization {
            kind: serde_kind(&e),
        }
    }
}

impl From<crate::migrate::MigrateError> for SqliteStoreError {
    fn from(e: crate::migrate::MigrateError) -> Self {
        match e {
            crate::migrate::MigrateError::ChecksumMismatch { version, .. } => {
                SqliteStoreError::MigrationChecksumMismatch { version }
            }
            crate::migrate::MigrateError::FutureVersion { found, known } => {
                SqliteStoreError::MigrationFutureVersion { found, known }
            }
            crate::migrate::MigrateError::AddColumnNotAllowed {
                version, allowed, ..
            } => SqliteStoreError::AddColumnNotAllowed { version, allowed },
            crate::migrate::MigrateError::Db(kind) => SqliteStoreError::MigrationFailed { kind },
        }
    }
}
