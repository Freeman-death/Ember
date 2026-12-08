//! P5 Milestone 1: security mode separation + fail-closed scope gate.
//!
//! Defensive, local, offline design only. This module adds:
//! * a security data-root / database / settings resolution that runs
//!   parallel to (and disjoint from) personal `~/.ember`,
//! * a versioned scope manifest validated *before* any evidence access,
//! * a tiny standalone security SQLite store (refusal records only; no
//!   personal tables, no evidence content).
//!
//! It deliberately never calls the personal credential resolver, never
//! opens the personal `Db`, and never starts a provider/session. Later
//! milestones (capabilities, intake, snapshots, reports, budgets) are
//! out of scope here.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use crate::config::home_dir;
use crate::store::now_unix;

// ---------------------------------------------------------------------------
// Mode + resolution (parallel to personal; zero cross-reads by construction)
// ---------------------------------------------------------------------------

/// Explicit security-mode selector. Default (no `security` subcommand) is
/// always personal; nothing in this module is env-inferred into existence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Personal,
    Security,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Personal => "personal",
            Mode::Security => "security",
        }
    }
}

/// Security data dir from an env lookup: `$EMBER_SECURITY_DATA_DIR` ->
/// `$XDG_DATA_HOME/ember-security` -> `$HOME/.ember-security` (sibling of
/// personal `$HOME/.ember`, never inside it). Personal env vars
/// (`EMBER_DATA_DIR`, `EMBER_DB`) are never consulted here.
pub fn resolve_security_data_dir_from<F: Fn(&str) -> Option<String>>(
    lookup: &F,
    home: &Path,
) -> PathBuf {
    if let Some(v) = lookup("EMBER_SECURITY_DATA_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Some(v) = lookup("XDG_DATA_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v).join("ember-security");
        }
    }
    home.join(".ember-security")
}

pub fn resolve_security_data_dir() -> PathBuf {
    resolve_security_data_dir_from(&|n| std::env::var(n).ok(), &home_dir())
}

/// Security DB path: `$EMBER_SECURITY_DB` -> `<security_dir>/security.db`.
/// Personal `EMBER_DB` is never consulted.
pub fn resolve_security_db_path_from<F: Fn(&str) -> Option<String>>(
    lookup: &F,
    data_dir: &Path,
) -> PathBuf {
    if let Some(v) = lookup("EMBER_SECURITY_DB") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    data_dir.join("security.db")
}

pub fn resolve_security_db_path(data_dir: &Path) -> PathBuf {
    resolve_security_db_path_from(&|n| std::env::var(n).ok(), data_dir)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub settings_path: PathBuf,
}

impl SecurityConfig {
    pub fn from_lookup<F: Fn(&str) -> Option<String>>(lookup: &F, home: &Path) -> Self {
        let data_dir = resolve_security_data_dir_from(lookup, home);
        let db_path = resolve_security_db_path_from(lookup, &data_dir);
        let settings_path = data_dir.join("settings.json");
        Self {
            data_dir,
            db_path,
            settings_path,
        }
    }

    pub fn resolve() -> Self {
        Self::from_lookup(&|n| std::env::var(n).ok(), &home_dir())
    }

    pub fn mode(&self) -> Mode {
        Mode::Security
    }
}

/// Lexically normalized absolute path (`.`/`..` resolved without touching
/// the filesystem). Used as a final idempotent pass over canonical forms.
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push(Path::new("/")),
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (normalize_lexical(a), normalize_lexical(b));
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

fn absolutize(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Physical resolution without creating anything: absolutize against `cwd`,
/// then walk components left-to-right maintaining a symlink-free prefix.
/// Existing components are canonicalized (so case-variant names on
/// case-insensitive filesystems converge); symlinks (including dangling
/// ones and the final component) are followed via `read_link`; a missing
/// component is appended lexically but processing *continues*, so a later
/// `..` pops it and subsequent components are stat'd again against the
/// existing prefix they re-enter (e.g. `missing/../link` still follows the
/// symlink — the tail is never purely lexical). `..` after a symlink
/// therefore pops the *target's* parent, matching filesystem semantics.
/// Fails closed on symlink loops or unstatable existing prefixes.
fn canonicalize_existing_prefix(path: &Path, cwd: &Path) -> Result<PathBuf, ScopeError> {
    resolve_canonical(&absolutize(path, cwd), 0)
}

fn resolve_canonical(abs: &Path, depth: usize) -> Result<PathBuf, ScopeError> {
    if depth > 40 {
        return Err(ScopeError::Separation(
            "symlink loop in configured path".into(),
        ));
    }
    let comps: Vec<Component<'_>> = abs.components().collect();
    let mut cur = PathBuf::from("/");
    let mut i = 0;
    while i < comps.len() {
        match &comps[i] {
            Component::RootDir => cur = PathBuf::from("/"),
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(name) => {
                let candidate = cur.join(name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let target = std::fs::read_link(&candidate).map_err(|e| {
                            ScopeError::Separation(format!(
                                "cannot read link {}: {e}",
                                candidate.display()
                            ))
                        })?;
                        let target_abs = absolutize(&target, &cur);
                        cur = resolve_canonical(&target_abs, depth + 1)?;
                    }
                    Ok(_) => {
                        cur = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // Append lexically and CONTINUE: a later `..`
                        // may pop this component and re-enter an existing
                        // prefix whose following components must still be
                        // stat'd physically (symlink/case resolution).
                        cur.push(name);
                    }
                    Err(e) => {
                        return Err(ScopeError::Separation(format!(
                            "cannot stat configured path {}: {e}",
                            candidate.display()
                        )))
                    }
                }
            }
        }
        i += 1;
    }
    Ok(cur)
}

/// Fail closed if the security roots overlap the personal roots in either
/// direction. All six configured paths (both modes' root/db/settings) are
/// canonicalized physically first — relative, `../`, and symlink spellings
/// of the same location compare equal — before overlap is decided, and
/// every personal×security pair is checked (a settings symlink pointing
/// across modes is caught directly, not only transitively via its root).
/// Opens nothing for writing and creates nothing.
pub fn assert_mode_separation(
    personal_dir: &Path,
    personal_db: &Path,
    security: &SecurityConfig,
) -> Result<(), ScopeError> {
    let cwd = std::env::current_dir()
        .map_err(|e| ScopeError::Separation(format!("cannot resolve current directory: {e}")))?;
    assert_mode_separation_with_cwd(personal_dir, personal_db, security, &cwd)
}

fn assert_mode_separation_with_cwd(
    personal_dir: &Path,
    personal_db: &Path,
    security: &SecurityConfig,
    cwd: &Path,
) -> Result<(), ScopeError> {
    let pd = canonicalize_existing_prefix(personal_dir, cwd)?;
    let pdb = canonicalize_existing_prefix(personal_db, cwd)?;
    let pset = canonicalize_existing_prefix(&personal_dir.join("settings.json"), cwd)?;
    let sd = canonicalize_existing_prefix(&security.data_dir, cwd)?;
    let sdb = canonicalize_existing_prefix(&security.db_path, cwd)?;
    let sset = canonicalize_existing_prefix(&security.settings_path, cwd)?;
    if paths_overlap(&pd, &sd) {
        return Err(ScopeError::Separation(
            "security data root overlaps personal data root".into(),
        ));
    }
    if paths_overlap(&pd, &sdb) || paths_overlap(&pdb, &sd) || sdb == pdb {
        return Err(ScopeError::Separation(
            "security database path overlaps personal state".into(),
        ));
    }
    if paths_overlap(&pd, &sset) {
        return Err(ScopeError::Separation(
            "security settings path overlaps personal state".into(),
        ));
    }
    // Remaining cross pairs, checked directly so an outgoing settings
    // symlink cannot hide behind its (disjoint) lexical root.
    if paths_overlap(&pdb, &sset)
        || paths_overlap(&pset, &sd)
        || paths_overlap(&pset, &sdb)
        || paths_overlap(&pset, &sset)
    {
        return Err(ScopeError::Separation(
            "personal and security state paths overlap".into(),
        ));
    }
    Ok(())
}

/// Fail closed if `path` (an arbitrary caller-supplied file, e.g. a
/// backup/restore operand) physically overlaps any security-mode root,
/// database, or settings file. Creates nothing.
pub fn assert_path_outside_security_roots(
    path: &Path,
    security: &SecurityConfig,
) -> Result<(), ScopeError> {
    let cwd = std::env::current_dir()
        .map_err(|e| ScopeError::Separation(format!("cannot resolve current directory: {e}")))?;
    assert_path_outside_security_roots_with_cwd(path, security, &cwd)
}

fn assert_path_outside_security_roots_with_cwd(
    path: &Path,
    security: &SecurityConfig,
    cwd: &Path,
) -> Result<(), ScopeError> {
    let target = canonicalize_existing_prefix(path, cwd)?;
    for root in [
        canonicalize_existing_prefix(&security.data_dir, cwd)?,
        canonicalize_existing_prefix(&security.db_path, cwd)?,
        canonicalize_existing_prefix(&security.settings_path, cwd)?,
    ] {
        if paths_overlap(&target, &root) {
            return Err(ScopeError::Separation(format!(
                "path {} overlaps security-mode state",
                path.display()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Security settings (separate file under the security root only)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecuritySettings {
    pub owner: String,
    pub workspace_id: String,
}

pub fn load_security_settings(path: &Path) -> Result<SecuritySettings, ScopeError> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| ScopeError::Settings(format!("cannot read security settings: {e}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ScopeError::Settings(
            "security settings must be a regular file (symlinks refused)".into(),
        ));
    }
    if meta.len() > 64 * 1024 {
        return Err(ScopeError::Settings(
            "security settings exceed 64 KiB".into(),
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| ScopeError::Settings(format!("cannot read security settings: {e}")))?;
    let settings: SecuritySettings = serde_json::from_str(&text)
        .map_err(|e| ScopeError::Settings(format!("malformed security settings: {e}")))?;
    if settings.owner.trim().is_empty() || settings.workspace_id.trim().is_empty() {
        return Err(ScopeError::Settings(
            "security settings owner/workspace_id must be non-empty".into(),
        ));
    }
    Ok(settings)
}

pub fn save_security_settings(path: &Path, settings: &SecuritySettings) -> Result<(), ScopeError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ScopeError::Settings(format!("cannot create security dir: {e}")))?;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(settings)
        .map_err(|e| ScopeError::Settings(format!("cannot encode security settings: {e}")))?;
    std::fs::write(&tmp, text)
        .map_err(|e| ScopeError::Settings(format!("cannot write security settings: {e}")))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| ScopeError::Settings(format!("cannot install security settings: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Clock (injectable; expiry checks never sleep)
// ---------------------------------------------------------------------------

pub trait Clock: Send + Sync {
    fn now_unix(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> i64 {
        now_unix()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now_unix(&self) -> i64 {
        self.0
    }
}

// ---------------------------------------------------------------------------
// Errors (stable codes; details never contain evidence content)
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ScopeError {
    #[error("scope manifest missing")]
    MissingManifest,
    #[error("scope manifest malformed: {0}")]
    Malformed(String),
    #[error("scope manifest missing field: {0}")]
    MissingField(String),
    #[error("scope manifest unsupported field: {0}")]
    UnsupportedField(String),
    #[error("scope manifest unsupported schema version: {0}")]
    UnsupportedSchema(u64),
    #[error("scope owner mismatch")]
    OwnerMismatch,
    #[error("scope workspace mismatch")]
    WorkspaceMismatch,
    #[error("scope not yet valid")]
    NotYetValid,
    #[error("scope expired")]
    Expired,
    #[error("scope revision mismatch for {0}")]
    RevisionMismatch(String),
    #[error("activity not permitted: {0}")]
    ActivityNotAllowed(String),
    #[error("unsupported activity: {0}")]
    UnsupportedActivity(String),
    #[error("input outside authorized scope: {0}")]
    PathNotAllowed(String),
    #[error("path traversal rejected: {0}")]
    PathTraversal(String),
    #[error("path escapes authorized root: {0}")]
    PathEscape(String),
    #[error("path excluded by scope manifest: {0}")]
    ExcludedPath(String),
    #[error("symlink in scoped path rejected: {0}")]
    SymlinkPath(String),
    #[error("scoped path not found: {0}")]
    PathNotFound(String),
    #[error("scope manifest hash mismatch")]
    HashMismatch,
    #[error("scope manifest out of bounds: {0}")]
    OutOfBounds(String),
    #[error("mode separation violated: {0}")]
    Separation(String),
    #[error("security settings: {0}")]
    Settings(String),
    #[error("security store: {0}")]
    Database(String),
}

impl ScopeError {
    pub fn code(&self) -> &'static str {
        match self {
            ScopeError::MissingManifest => "SCOPE_MANIFEST_MISSING",
            ScopeError::Malformed(_) => "SCOPE_MALFORMED",
            ScopeError::MissingField(_) => "SCOPE_MISSING_FIELD",
            ScopeError::UnsupportedField(_) => "SCOPE_UNSUPPORTED_FIELD",
            ScopeError::UnsupportedSchema(_) => "SCOPE_UNSUPPORTED_SCHEMA",
            ScopeError::OwnerMismatch => "SCOPE_OWNER_MISMATCH",
            ScopeError::WorkspaceMismatch => "SCOPE_WORKSPACE_MISMATCH",
            ScopeError::NotYetValid => "SCOPE_NOT_YET_VALID",
            ScopeError::Expired => "SCOPE_EXPIRED",
            ScopeError::RevisionMismatch(_) => "SCOPE_REVISION_MISMATCH",
            ScopeError::ActivityNotAllowed(_) => "SCOPE_ACTIVITY_NOT_ALLOWED",
            ScopeError::UnsupportedActivity(_) => "SCOPE_UNSUPPORTED_ACTIVITY",
            ScopeError::PathNotAllowed(_) => "SCOPE_PATH_NOT_ALLOWED",
            ScopeError::PathTraversal(_) => "SCOPE_PATH_TRAVERSAL",
            ScopeError::PathEscape(_) => "SCOPE_PATH_ESCAPE",
            ScopeError::ExcludedPath(_) => "SCOPE_EXCLUDED_PATH",
            ScopeError::SymlinkPath(_) => "SCOPE_SYMLINK",
            ScopeError::PathNotFound(_) => "SCOPE_PATH_NOT_FOUND",
            ScopeError::HashMismatch => "SCOPE_HASH_MISMATCH",
            ScopeError::OutOfBounds(_) => "SCOPE_OUT_OF_BOUNDS",
            ScopeError::Separation(_) => "MODE_SEPARATION_VIOLATED",
            ScopeError::Settings(_) => "SECURITY_SETTINGS_ERROR",
            ScopeError::Database(_) => "SECURITY_STORE_ERROR",
        }
    }

    /// Operator next action (no stack traces, no personal-state paths).
    pub fn next_action(&self) -> &'static str {
        match self {
            ScopeError::MissingManifest => {
                "create a scope manifest (schema_version 1) and pass --manifest <path>"
            }
            ScopeError::Expired => "renew the scope manifest validity window",
            ScopeError::NotYetValid => "check issued_at / expires_at against the current time",
            ScopeError::HashMismatch => {
                "regenerate manifest_hash over the canonical manifest contents"
            }
            ScopeError::RevisionMismatch(_) => {
                "bind the input to the exact authorized revision, or revise the manifest"
            }
            ScopeError::Separation(_) => {
                "point EMBER_DATA_DIR/EMBER_DB and EMBER_SECURITY_DATA_DIR/EMBER_SECURITY_DB to disjoint roots"
            }
            _ => "fix the scope manifest / selection and retry; no evidence was opened",
        }
    }
}

/// A failed validation carrying the locally computed manifest fingerprint
/// when the manifest parsed far enough to hash (never the declared hash).
/// `None` only when no manifest contents could be parsed (missing,
/// symlink, oversize, malformed JSON, missing/unknown field). Presence of
/// a hash is forensic audit binding under `P5.md` §5.2, not trust: the
/// `check_code` on the refusal row remains authoritative.
#[derive(Debug)]
pub struct ScopeFailure {
    pub error: ScopeError,
    pub manifest_hash: Option<String>,
}

impl ScopeFailure {
    pub fn code(&self) -> &'static str {
        self.error.code()
    }

    pub fn next_action(&self) -> &'static str {
        self.error.next_action()
    }
}

impl std::fmt::Display for ScopeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for ScopeFailure {}

// ---------------------------------------------------------------------------
// Scope manifest schema v1 + validation (before any evidence access)
// ---------------------------------------------------------------------------

pub const SUPPORTED_SCHEMA_VERSION: u64 = 1;
/// Closed P5 activity set (§5.2): anything else is denied by construction.
pub const PERMITTED_ACTIVITIES_V1: [&str; 3] = ["import", "triage", "draft"];
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_AUTHORIZED_INPUTS: usize = 256;
const MAX_EXCLUSIONS: usize = 256;
const MAX_ACTIVITIES: usize = 16;
const MAX_TTL_SECS: i64 = 366 * 24 * 3600;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInput {
    path: String,
    revision: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    schema_version: u64,
    owner: String,
    workspace_id: String,
    authorized_inputs: Vec<RawInput>,
    permitted_activities: Vec<String>,
    exclusions: Vec<String>,
    issued_at: i64,
    expires_at: i64,
    /// Required (P5.md §5.2): a hashless manifest is refused as a missing
    /// field before any other semantic check can pass.
    manifest_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizedInput {
    pub rel_path: String,
    pub revision: String,
}

/// Caller-supplied expectations. All fields required; no wildcard bypass.
pub struct ExpectedScope<'a> {
    pub owner: &'a str,
    pub workspace_id: &'a str,
    /// Directory that relative authorized/excluded/input paths resolve under.
    pub authorized_root: &'a Path,
}

/// A manifest that passed every check. Only the validator constructs this.
#[derive(Clone, Debug)]
pub struct ValidatedScope {
    owner: String,
    workspace_id: String,
    manifest_hash: String,
    permitted_activities: Vec<String>,
    authorized_inputs: Vec<AuthorizedInput>,
    exclusions: Vec<String>,
    authorized_root: PathBuf,
}

impl ValidatedScope {
    pub fn manifest_hash(&self) -> &str {
        &self.manifest_hash
    }
    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn check_activity(&self, activity: &str) -> Result<(), ScopeError> {
        if !PERMITTED_ACTIVITIES_V1.contains(&activity) {
            return Err(ScopeError::UnsupportedActivity(activity.to_string()));
        }
        if !self.permitted_activities.iter().any(|a| a == activity) {
            return Err(ScopeError::ActivityNotAllowed(activity.to_string()));
        }
        Ok(())
    }

    /// Resolve a candidate relative input path under the authorized root,
    /// enforcing authorization, exclusions (exclusions win), revision,
    /// symlink rejection, and containment. Opens no file content.
    pub fn check_input(&self, rel_path: &str, revision: &str) -> Result<PathBuf, ScopeError> {
        validate_rel_path(rel_path)?;
        let mut matched: Option<&AuthorizedInput> = None;
        for input in &self.authorized_inputs {
            if rel_path == input.rel_path || rel_under(rel_path, &input.rel_path) {
                matched = Some(input);
                break;
            }
        }
        let Some(input) = matched else {
            return Err(ScopeError::PathNotAllowed(rel_path.to_string()));
        };
        if revision != input.revision {
            return Err(ScopeError::RevisionMismatch(rel_path.to_string()));
        }
        if self
            .exclusions
            .iter()
            .any(|ex| rel_path == ex.as_str() || rel_under(rel_path, ex))
        {
            return Err(ScopeError::ExcludedPath(rel_path.to_string()));
        }
        let canonical_input = resolve_existing(&self.authorized_root, rel_path)?;
        // Canonical exclusion recheck (M1): lexical spelling misses the
        // same file reached under a case-variant name on case-insensitive
        // filesystems, or through a symlink alias. The filesystem itself
        // decides — no string case-folding (which would false-positive on
        // case-sensitive filesystems where both names are distinct files).
        // Authorization stays lexical/exact above; only exclusions widen.
        for ex in &self.exclusions {
            let ex_abs = absolutize(Path::new(ex), &self.authorized_root);
            let ex_canon = canonicalize_existing_prefix(&ex_abs, &self.authorized_root)
                .map_err(|_| ScopeError::ExcludedPath(rel_path.to_string()))?;
            if canonical_input == ex_canon || canonical_input.starts_with(&ex_canon) {
                return Err(ScopeError::ExcludedPath(rel_path.to_string()));
            }
        }
        Ok(canonical_input)
    }

    /// The gate: activity + input are fully checked *before* `opener` runs.
    /// On any refusal `opener` is never invoked (zero evidence reads).
    pub fn with_evidence<T>(
        &self,
        activity: &str,
        rel_path: &str,
        revision: &str,
        opener: impl FnOnce(PathBuf) -> T,
    ) -> Result<T, ScopeError> {
        self.check_activity(activity)?;
        let resolved = self.check_input(rel_path, revision)?;
        Ok(opener(resolved))
    }
}

/// Load + validate a manifest file, then gate one evidence open behind the
/// validated scope. The manifest file itself may always be read; the
/// evidence file is opened only after every check passes.
pub fn gate_evidence_access<T>(
    manifest_path: &Path,
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
    activity: &str,
    rel_path: &str,
    revision: &str,
    opener: impl FnOnce(PathBuf) -> T,
) -> Result<T, ScopeError> {
    gate_evidence_access_detailed(
        manifest_path,
        expected,
        clock,
        activity,
        rel_path,
        revision,
        opener,
    )
    .map_err(|f| f.error)
}

/// Like [`gate_evidence_access`], but a refusal also carries the locally
/// computed manifest hash (when the manifest parsed) for audit recording.
pub fn gate_evidence_access_detailed<T>(
    manifest_path: &Path,
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
    activity: &str,
    rel_path: &str,
    revision: &str,
    opener: impl FnOnce(PathBuf) -> T,
) -> Result<T, ScopeFailure> {
    let validated = load_and_validate_detailed(manifest_path, expected, clock)?;
    let hash = validated.manifest_hash().to_owned();
    validated
        .with_evidence(activity, rel_path, revision, opener)
        .map_err(|e| ScopeFailure {
            error: e,
            manifest_hash: Some(hash),
        })
}

pub fn load_and_validate(
    manifest_path: &Path,
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
) -> Result<ValidatedScope, ScopeError> {
    load_and_validate_detailed(manifest_path, expected, clock).map_err(|f| f.error)
}

/// Like [`load_and_validate`], but failures carry the computed manifest
/// hash when the manifest parsed (see [`ScopeFailure`]).
pub fn load_and_validate_detailed(
    manifest_path: &Path,
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
) -> Result<ValidatedScope, ScopeFailure> {
    let fail = |error: ScopeError| ScopeFailure {
        error,
        manifest_hash: None,
    };
    let meta = std::fs::symlink_metadata(manifest_path).map_err(|e| {
        fail(if e.kind() == std::io::ErrorKind::NotFound {
            ScopeError::MissingManifest
        } else {
            ScopeError::Malformed(format!("cannot stat scope manifest: {e}"))
        })
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(fail(ScopeError::Malformed(
            "scope manifest must be a regular file (symlinks refused)".into(),
        )));
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(fail(ScopeError::OutOfBounds(
            "scope manifest exceeds 1 MiB".into(),
        )));
    }
    let bytes = std::fs::read(manifest_path).map_err(|e| {
        fail(ScopeError::Malformed(format!(
            "cannot read scope manifest: {e}"
        )))
    })?;
    validate_manifest_bytes_detailed(&bytes, expected, clock)
}

pub fn validate_manifest_bytes(
    bytes: &[u8],
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
) -> Result<ValidatedScope, ScopeError> {
    validate_manifest_bytes_detailed(bytes, expected, clock).map_err(|f| f.error)
}

/// Like [`validate_manifest_bytes`], but failures carry the computed
/// manifest hash when the manifest parsed (see [`ScopeFailure`]).
pub fn validate_manifest_bytes_detailed(
    bytes: &[u8],
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
) -> Result<ValidatedScope, ScopeFailure> {
    let raw: RawManifest = serde_json::from_slice(bytes).map_err(|e| {
        let msg = e.to_string();
        let error = if msg.contains("unknown field") {
            ScopeError::UnsupportedField(msg)
        } else if msg.contains("missing field") {
            ScopeError::MissingField(msg)
        } else {
            ScopeError::Malformed(msg)
        };
        ScopeFailure {
            error,
            manifest_hash: None,
        }
    })?;
    // Fingerprint first: every post-parse refusal (schema, bounds,
    // duplicates, hash mismatch itself, owner/expiry, ...) is auditable
    // against the locally computed hash, never the declared one.
    let computed_hash = canonical_hash(&raw);
    validate_parsed_manifest(raw, &computed_hash, expected, clock).map_err(|e| ScopeFailure {
        error: e,
        manifest_hash: Some(computed_hash),
    })
}

fn validate_parsed_manifest(
    raw: RawManifest,
    computed_hash: &str,
    expected: &ExpectedScope<'_>,
    clock: &dyn Clock,
) -> Result<ValidatedScope, ScopeError> {
    if raw.schema_version != SUPPORTED_SCHEMA_VERSION {
        return Err(ScopeError::UnsupportedSchema(raw.schema_version));
    }
    if raw.owner.is_empty() || raw.owner.len() > 128 {
        return Err(ScopeError::Malformed("owner must be 1..=128 bytes".into()));
    }
    if raw.workspace_id.is_empty() || raw.workspace_id.len() > 128 {
        return Err(ScopeError::Malformed(
            "workspace_id must be 1..=128 bytes".into(),
        ));
    }
    if raw.authorized_inputs.is_empty() || raw.authorized_inputs.len() > MAX_AUTHORIZED_INPUTS {
        return Err(ScopeError::OutOfBounds(
            "authorized_inputs must have 1..=256 entries".into(),
        ));
    }
    if raw.exclusions.len() > MAX_EXCLUSIONS {
        return Err(ScopeError::OutOfBounds(
            "exclusions exceed 256 entries".into(),
        ));
    }
    if raw.permitted_activities.is_empty() || raw.permitted_activities.len() > MAX_ACTIVITIES {
        return Err(ScopeError::OutOfBounds(
            "permitted_activities must have 1..=16 entries".into(),
        ));
    }
    if raw.issued_at < 0 || raw.expires_at <= raw.issued_at {
        return Err(ScopeError::Malformed(
            "issued_at must be >= 0 and < expires_at".into(),
        ));
    }
    if raw.expires_at - raw.issued_at > MAX_TTL_SECS {
        return Err(ScopeError::OutOfBounds(
            "scope validity window exceeds 366 days".into(),
        ));
    }
    // Activities: closed set, no duplicates.
    let mut seen_activities = BTreeSet::new();
    for activity in &raw.permitted_activities {
        if !PERMITTED_ACTIVITIES_V1.contains(&activity.as_str()) {
            return Err(ScopeError::UnsupportedActivity(activity.clone()));
        }
        if !seen_activities.insert(activity.clone()) {
            return Err(ScopeError::Malformed(format!(
                "duplicate permitted activity: {activity}"
            )));
        }
    }
    // Authorized inputs + exclusions: lexical path rules, no duplicates.
    let mut seen_inputs = BTreeSet::new();
    for input in &raw.authorized_inputs {
        validate_rel_path(&input.path)?;
        if input.revision.is_empty() || input.revision.len() > 256 {
            return Err(ScopeError::Malformed(format!(
                "authorized input {} revision must be 1..=256 bytes",
                input.rel_path_label()
            )));
        }
        if !seen_inputs.insert(input.path.clone()) {
            return Err(ScopeError::Malformed(format!(
                "duplicate authorized input: {}",
                input.path
            )));
        }
    }
    let mut seen_exclusions = BTreeSet::new();
    for exclusion in &raw.exclusions {
        validate_rel_path(exclusion)?;
        if !seen_exclusions.insert(exclusion.clone()) {
            return Err(ScopeError::Malformed(format!(
                "duplicate exclusion: {exclusion}"
            )));
        }
    }
    // An authorized input wholly inside an exclusion can never be used;
    // refuse the manifest itself. An exclusion *inside* an authorized tree
    // is the normal carve-out and stays allowed (exclusions win at use).
    for input in &raw.authorized_inputs {
        for exclusion in &raw.exclusions {
            if input.path == *exclusion || rel_under(&input.path, exclusion) {
                return Err(ScopeError::OutOfBounds(format!(
                    "authorized input {} is covered by exclusion {}",
                    input.path, exclusion
                )));
            }
        }
    }

    // Hash over canonical contents (sorted keys via BTreeMap-backed Value,
    // sorted arrays). `manifest_hash` is required: missing fails at parse
    // as SCOPE_MISSING_FIELD; present-but-malformed or mismatched refuses.
    if raw.manifest_hash.len() != 64
        || !raw
            .manifest_hash
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(ScopeError::Malformed(
            "manifest_hash must be 64 lowercase hex characters".into(),
        ));
    }
    if raw.manifest_hash != computed_hash {
        return Err(ScopeError::HashMismatch);
    }

    if raw.owner != expected.owner {
        return Err(ScopeError::OwnerMismatch);
    }
    if raw.workspace_id != expected.workspace_id {
        return Err(ScopeError::WorkspaceMismatch);
    }

    let now = clock.now_unix();
    if now < raw.issued_at {
        return Err(ScopeError::NotYetValid);
    }
    if now >= raw.expires_at {
        return Err(ScopeError::Expired);
    }

    let authorized_root = std::fs::canonicalize(expected.authorized_root)
        .map_err(|e| ScopeError::OutOfBounds(format!("authorized root unavailable: {e}")))?;
    if !authorized_root.is_dir() {
        return Err(ScopeError::OutOfBounds(
            "authorized root is not a directory".into(),
        ));
    }
    // Static containment/symlink check over the existing prefix of every
    // authorized input. A not-yet-existing suffix is allowed here and is
    // refused at `check_input` time if still missing.
    for input in &raw.authorized_inputs {
        check_existing_prefix(&authorized_root, &input.path)?;
    }

    Ok(ValidatedScope {
        owner: raw.owner,
        workspace_id: raw.workspace_id,
        manifest_hash: computed_hash.to_string(),
        permitted_activities: raw.permitted_activities,
        authorized_inputs: raw
            .authorized_inputs
            .iter()
            .map(|i| AuthorizedInput {
                rel_path: i.path.clone(),
                revision: i.revision.clone(),
            })
            .collect(),
        exclusions: raw.exclusions,
        authorized_root,
    })
}

impl RawInput {
    fn rel_path_label(&self) -> &str {
        &self.path
    }
}

fn canonical_hash(raw: &RawManifest) -> String {
    let mut inputs: Vec<&RawInput> = raw.authorized_inputs.iter().collect();
    inputs.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.revision.cmp(&b.revision))
    });
    let mut exclusions = raw.exclusions.clone();
    exclusions.sort();
    let mut activities = raw.permitted_activities.clone();
    activities.sort();
    let value = serde_json::json!({
        "authorized_inputs": inputs
            .iter()
            .map(|i| serde_json::json!({"path": i.path, "revision": i.revision}))
            .collect::<Vec<_>>(),
        "exclusions": exclusions,
        "expires_at": raw.expires_at,
        "issued_at": raw.issued_at,
        "owner": raw.owner,
        "permitted_activities": activities,
        "schema_version": raw.schema_version,
        "workspace_id": raw.workspace_id,
    });
    let canonical = serde_json::to_string(&value).unwrap_or_default();
    let digest = Sha256::digest(canonical.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lexical rules for manifest-relative paths: relative, `/`-separated,
/// `Normal` components only. `..`/absolute -> traversal class.
fn validate_rel_path(rel: &str) -> Result<(), ScopeError> {
    if rel.is_empty() || rel.len() > 1024 {
        return Err(ScopeError::OutOfBounds(format!(
            "scoped path length out of bounds: {rel}"
        )));
    }
    if rel.contains('\\') || rel.chars().any(|c| c.is_control()) {
        return Err(ScopeError::Malformed(format!(
            "scoped path contains forbidden characters: {rel}"
        )));
    }
    let path = Path::new(rel);
    if path.is_absolute() {
        return Err(ScopeError::PathTraversal(rel.to_string()));
    }
    if rel.split('/').any(|part| part.is_empty() || part == ".") {
        return Err(ScopeError::Malformed(format!(
            "scoped path contains an empty or '.' component: {rel}"
        )));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(c) => {
                if c.len() > 255 {
                    return Err(ScopeError::OutOfBounds(format!(
                        "scoped path component too long: {rel}"
                    )));
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ScopeError::PathTraversal(rel.to_string()));
            }
            Component::CurDir => {
                return Err(ScopeError::Malformed(format!(
                    "scoped path contains '.' component: {rel}"
                )));
            }
        }
    }
    Ok(())
}

/// True when `rel` is strictly under `prefix` (component-wise).
fn rel_under(rel: &str, prefix: &str) -> bool {
    let rel_parts: Vec<&str> = rel.split('/').collect();
    let prefix_parts: Vec<&str> = prefix.split('/').collect();
    rel_parts.len() > prefix_parts.len() && rel_parts[..prefix_parts.len()] == prefix_parts[..]
}

fn check_existing_prefix(root: &Path, rel: &str) -> Result<(), ScopeError> {
    let mut current = root.to_path_buf();
    for part in rel.split('/') {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ScopeError::SymlinkPath(rel.to_string()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(ScopeError::Malformed(format!(
                    "cannot stat scoped path {rel}: {e}"
                )))
            }
        }
    }
    // Fully existing: canonical form must stay inside the root.
    let canonical = std::fs::canonicalize(root.join(rel))
        .map_err(|_| ScopeError::PathNotFound(rel.to_string()))?;
    if !canonical.starts_with(root) {
        return Err(ScopeError::PathEscape(rel.to_string()));
    }
    Ok(())
}

fn resolve_existing(root: &Path, rel: &str) -> Result<PathBuf, ScopeError> {
    check_existing_prefix(root, rel)?;
    let canonical = std::fs::canonicalize(root.join(rel))
        .map_err(|_| ScopeError::PathNotFound(rel.to_string()))?;
    if !canonical.starts_with(root) {
        return Err(ScopeError::PathEscape(rel.to_string()));
    }
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// Standalone security store: refusal records, run/skill provenance, and
// catalog diagnostics (no evidence content, no skill bodies)
// ---------------------------------------------------------------------------

pub const SECURITY_SCHEMA_VERSION: i64 = 2;

const SECURITY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sec_metadata (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS scope_refusals (
    id INTEGER PRIMARY KEY,
    check_code TEXT NOT NULL,
    manifest_hash TEXT,
    at_unix INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS security_runs (
    id INTEGER PRIMARY KEY,
    at_unix INTEGER NOT NULL,
    pack_version TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS run_skill_provenance (
    run_id INTEGER NOT NULL,
    skill_name TEXT NOT NULL,
    skill_version TEXT NOT NULL,
    body_hash TEXT NOT NULL,
    PRIMARY KEY (run_id, skill_name)
);
CREATE TABLE IF NOT EXISTS catalog_diagnostics (
    id INTEGER PRIMARY KEY,
    check_code TEXT NOT NULL,
    tool_id TEXT NOT NULL,
    expected_digest TEXT,
    actual_digest TEXT NOT NULL,
    catalog_version TEXT NOT NULL,
    at_unix INTEGER NOT NULL
);
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalRecord {
    pub id: i64,
    pub check_code: String,
    pub manifest_hash: Option<String>,
    pub at_unix: i64,
}

pub struct SecurityDb {
    conn: Connection,
}

impl SecurityDb {
    /// Open/create the security-only database. Never opens personal paths;
    /// callers must pass a path already separation-checked by
    /// [`assert_mode_separation`] where personal roots are known.
    pub fn open(path: &Path) -> Result<Self, ScopeError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ScopeError::Database(format!("cannot create security dir: {e}")))?;
        }
        let conn = Connection::open(path)
            .map_err(|e| ScopeError::Database(format!("cannot open security db: {e}")))?;
        // Schema-version pre-check BEFORE any pragma/DDL mutation: an
        // unsupported (e.g. future) version refuses with the DB file
        // untouched — no tables are created on a connection that refuses.
        let meta_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sec_metadata'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        if meta_tables > 0 {
            let existing = conn.query_row(
                "SELECT value FROM sec_metadata WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            );
            match existing {
                Ok(v) => {
                    let supported = v == SECURITY_SCHEMA_VERSION.to_string()
                        || (v == "1" && SECURITY_SCHEMA_VERSION == 2);
                    if !supported {
                        return Err(ScopeError::Database(
                            "unsupported security schema version; refusing to open".into(),
                        ));
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(e) => return Err(ScopeError::Database(e.to_string())),
            }
        }
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        conn.execute_batch(SECURITY_SCHEMA)
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM sec_metadata WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .ok();
        match existing.as_deref() {
            None => {
                conn.execute(
                    "INSERT INTO sec_metadata(key, value) VALUES('schema_version', ?1)",
                    params!(SECURITY_SCHEMA_VERSION.to_string()),
                )
                .map_err(|e| ScopeError::Database(e.to_string()))?;
            }
            Some(v) if v == SECURITY_SCHEMA_VERSION.to_string() => {}
            Some(v) if v == "1" && SECURITY_SCHEMA_VERSION == 2 => {
                // Additive v1 -> v2 (P6 M1): new tables were created by
                // the execute_batch above; refusal history is preserved.
                conn.execute(
                    "UPDATE sec_metadata SET value = ?1 WHERE key = 'schema_version'",
                    params![SECURITY_SCHEMA_VERSION.to_string()],
                )
                .map_err(|e| ScopeError::Database(e.to_string()))?;
            }
            Some(_) => {
                return Err(ScopeError::Database(
                    "unsupported security schema version; refusing to open".into(),
                ))
            }
        }
        Ok(Self { conn })
    }

    /// Record a scope refusal without any evidence content or scoped paths.
    pub fn record_refusal(
        &self,
        check_code: &str,
        manifest_hash: Option<&str>,
        at_unix: i64,
    ) -> Result<i64, ScopeError> {
        self.conn
            .execute(
                "INSERT INTO scope_refusals(check_code, manifest_hash, at_unix) VALUES(?1, ?2, ?3)",
                params![check_code, manifest_hash, at_unix],
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn refusals(&self) -> Result<Vec<RefusalRecord>, ScopeError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, check_code, manifest_hash, at_unix FROM scope_refusals ORDER BY id",
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(RefusalRecord {
                    id: r.get(0)?,
                    check_code: r.get(1)?,
                    manifest_hash: r.get(2)?,
                    at_unix: r.get(3)?,
                })
            })
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| ScopeError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    /// Record one security run and the exact first-party skill provenance
    /// it used (pack version + per-skill name/version/hash, P6 §5.1).
    /// Transactional: a run row never exists without its provenance rows.
    /// No skill body or evidence content is stored — hashes only.
    /// Provenance is validated against the pack pins before anything is
    /// written: a wrong pack version, unknown skill, or version/hash
    /// mismatch is refused and the DB is left unchanged. An empty
    /// provenance list or a duplicated skill is likewise refused.
    pub fn record_run(
        &self,
        at_unix: i64,
        pack_version: &str,
        skills: &[crate::security_skills::SkillProvenance],
    ) -> Result<i64, ScopeError> {
        if pack_version != crate::security_skills::PACK_VERSION {
            return Err(ScopeError::Database(format!(
                "unsupported skills pack version: {pack_version}"
            )));
        }
        if skills.is_empty() {
            return Err(ScopeError::Database(
                "security run provenance must name at least one activated skill".into(),
            ));
        }
        let mut seen_skills: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for s in skills {
            if !seen_skills.insert(s.skill_name.as_str()) {
                return Err(ScopeError::Database(format!(
                    "duplicate security skill in provenance: {}",
                    s.skill_name
                )));
            }
            let pin = crate::security_skills::pinned_skill(&s.skill_name).ok_or_else(|| {
                ScopeError::Database(format!(
                    "unknown security skill in provenance: {}",
                    s.skill_name
                ))
            })?;
            if s.pack_version != pack_version
                || s.skill_version != pin.version
                || s.body_hash != pin.body_hash
            {
                return Err(ScopeError::Database(format!(
                    "security skill provenance does not match pack pin for {}",
                    s.skill_name
                )));
            }
        }
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        tx.execute(
            "INSERT INTO security_runs(at_unix, pack_version) VALUES(?1, ?2)",
            params![at_unix, pack_version],
        )
        .map_err(|e| ScopeError::Database(e.to_string()))?;
        let run_id = tx.last_insert_rowid();
        for s in skills {
            tx.execute(
                "INSERT INTO run_skill_provenance(run_id, skill_name, skill_version, body_hash) \
                 VALUES(?1, ?2, ?3, ?4)",
                params![run_id, s.skill_name, s.skill_version, s.body_hash],
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        }
        tx.commit()
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        Ok(run_id)
    }

    pub fn runs(&self) -> Result<Vec<SecurityRunRecord>, ScopeError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, at_unix, pack_version FROM security_runs ORDER BY id")
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SecurityRunRecord {
                    id: r.get(0)?,
                    at_unix: r.get(1)?,
                    pack_version: r.get(2)?,
                })
            })
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| ScopeError::Database(e.to_string()))?);
        }
        Ok(out)
    }

    /// Exact activated-skill provenance recorded for one run.
    pub fn run_provenance(
        &self,
        run_id: i64,
    ) -> Result<Vec<crate::security_skills::SkillProvenance>, ScopeError> {
        let pack_version: Option<String> = self
            .conn
            .query_row(
                "SELECT pack_version FROM security_runs WHERE id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .ok();
        let Some(pack_version) = pack_version else {
            return Err(ScopeError::Database(format!(
                "unknown security run id: {run_id}"
            )));
        };
        let mut stmt = self
            .conn
            .prepare(
                "SELECT skill_name, skill_version, body_hash FROM run_skill_provenance \
                 WHERE run_id = ?1 ORDER BY skill_name",
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let rows = stmt
            .query_map(params![run_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let (skill_name, skill_version, body_hash) =
                row.map_err(|e| ScopeError::Database(e.to_string()))?;
            out.push(crate::security_skills::SkillProvenance {
                pack_version: pack_version.clone(),
                skill_name,
                skill_version,
                body_hash,
            });
        }
        Ok(out)
    }

    /// Record a catalog pin diagnostic (mismatch/revoked/not-found refusal
    /// or superseded-pin warning). Digests and ids only — never artifact
    /// bytes or content.
    pub fn record_catalog_diagnostic(
        &self,
        check_code: &str,
        tool_id: &str,
        expected_digest: Option<&str>,
        actual_digest: &str,
        catalog_version: &str,
        at_unix: i64,
    ) -> Result<i64, ScopeError> {
        self.conn
            .execute(
                "INSERT INTO catalog_diagnostics(check_code, tool_id, expected_digest, \
                 actual_digest, catalog_version, at_unix) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    check_code,
                    tool_id,
                    expected_digest,
                    actual_digest,
                    catalog_version,
                    at_unix
                ],
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn catalog_diagnostics(&self) -> Result<Vec<CatalogDiagnosticRecord>, ScopeError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, check_code, tool_id, expected_digest, actual_digest, \
                 catalog_version, at_unix FROM catalog_diagnostics ORDER BY id",
            )
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CatalogDiagnosticRecord {
                    id: r.get(0)?,
                    check_code: r.get(1)?,
                    tool_id: r.get(2)?,
                    expected_digest: r.get(3)?,
                    actual_digest: r.get(4)?,
                    catalog_version: r.get(5)?,
                    at_unix: r.get(6)?,
                })
            })
            .map_err(|e| ScopeError::Database(e.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| ScopeError::Database(e.to_string()))?);
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecurityRunRecord {
    pub id: i64,
    pub at_unix: i64,
    pub pack_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogDiagnosticRecord {
    pub id: i64,
    pub check_code: String,
    pub tool_id: String,
    pub expected_digest: Option<String>,
    pub actual_digest: String,
    pub catalog_version: String,
    pub at_unix: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(map: HashMap<String, String>) -> impl Fn(&str) -> Option<String> {
        move |n| map.get(n).cloned()
    }

    #[test]
    fn security_resolution_ignores_personal_env() {
        let home = Path::new("/tmp/home-test");
        let map: HashMap<String, String> = HashMap::from([
            ("EMBER_DATA_DIR".into(), "/tmp/personal".into()),
            ("EMBER_DB".into(), "/tmp/personal/ember.db".into()),
        ]);
        let cfg = SecurityConfig::from_lookup(&lookup(map), home);
        assert_eq!(cfg.data_dir, Path::new("/tmp/home-test/.ember-security"));
        assert_eq!(
            cfg.db_path,
            Path::new("/tmp/home-test/.ember-security/security.db")
        );
        assert_eq!(
            cfg.settings_path,
            Path::new("/tmp/home-test/.ember-security/settings.json")
        );
    }

    #[test]
    fn security_env_overrides_are_security_only() {
        let home = Path::new("/tmp/home-test");
        let map: HashMap<String, String> = HashMap::from([
            ("EMBER_SECURITY_DATA_DIR".into(), "/tmp/sec".into()),
            ("EMBER_SECURITY_DB".into(), "/tmp/sec/custom.db".into()),
        ]);
        let cfg = SecurityConfig::from_lookup(&lookup(map), home);
        assert_eq!(cfg.data_dir, Path::new("/tmp/sec"));
        assert_eq!(cfg.db_path, Path::new("/tmp/sec/custom.db"));
    }

    #[test]
    fn sibling_roots_do_not_overlap() {
        let home = Path::new("/tmp/home-test");
        let empty: HashMap<String, String> = HashMap::new();
        let cfg = SecurityConfig::from_lookup(&lookup(empty), home);
        let personal = home.join(".ember");
        assert!(assert_mode_separation(&personal, &personal.join("ember.db"), &cfg).is_ok());
    }

    #[test]
    fn overlapping_roots_refused_both_directions() {
        let home = Path::new("/tmp/home-test");
        let personal = home.join(".ember");
        // Security inside personal.
        let inside = SecurityConfig {
            data_dir: personal.join("security"),
            db_path: personal.join("security/security.db"),
            settings_path: personal.join("security/settings.json"),
        };
        assert_eq!(
            assert_mode_separation(&personal, &personal.join("ember.db"), &inside)
                .unwrap_err()
                .code(),
            "MODE_SEPARATION_VIOLATED"
        );
        // Personal inside security.
        let outer = SecurityConfig {
            data_dir: home.to_path_buf(),
            db_path: home.join("security.db"),
            settings_path: home.join("settings.json"),
        };
        assert!(assert_mode_separation(&personal, &personal.join("ember.db"), &outer).is_err());
    }

    #[test]
    fn rel_path_rules() {
        assert!(validate_rel_path("src/main.rs").is_ok());
        assert_eq!(
            validate_rel_path("../etc/passwd").unwrap_err().code(),
            "SCOPE_PATH_TRAVERSAL"
        );
        assert_eq!(
            validate_rel_path("/etc/passwd").unwrap_err().code(),
            "SCOPE_PATH_TRAVERSAL"
        );
        assert!(validate_rel_path("a/./b").is_err());
        assert!(validate_rel_path("a//b").is_err());
        assert!(rel_under("snap/dir/file.txt", "snap"));
        assert!(!rel_under("snap", "snap"));
        assert!(!rel_under("snap-evil/file", "snap"));
    }

    #[test]
    fn canonical_relative_and_parent_forms_overlap() {
        let td = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(td.path()).unwrap();
        let personal = base.join(".ember");
        std::fs::create_dir_all(&personal).unwrap();
        let personal_db = personal.join("ember.db");
        // Relative "sub" with cwd = personal resolves inside personal.
        let rel = SecurityConfig {
            data_dir: PathBuf::from("sub"),
            db_path: PathBuf::from("sub/security.db"),
            settings_path: PathBuf::from("sub/settings.json"),
        };
        assert_eq!(
            assert_mode_separation_with_cwd(&personal, &personal_db, &rel, &personal)
                .unwrap_err()
                .code(),
            "MODE_SEPARATION_VIOLATED"
        );
        // "../.ember" with cwd = personal parent's sibling dir resolves to personal.
        let parent_form = SecurityConfig {
            data_dir: base.join("elsewhere/../.ember"),
            db_path: base.join(".ember-security/security.db"),
            settings_path: base.join(".ember-security/settings.json"),
        };
        assert!(
            assert_mode_separation_with_cwd(&personal, &personal_db, &parent_form, &base).is_err()
        );
        // Legit relative security root under a non-personal cwd is fine.
        let ok_cfg = SecurityConfig {
            data_dir: PathBuf::from(".ember-security"),
            db_path: PathBuf::from(".ember-security/security.db"),
            settings_path: PathBuf::from(".ember-security/settings.json"),
        };
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        assert!(assert_mode_separation_with_cwd(
            &personal,
            &personal_db,
            &ok_cfg,
            &base.join("elsewhere")
        )
        .is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn canonical_symlink_db_and_dotdot_after_link() {
        let td = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(td.path()).unwrap();
        let personal = base.join(".ember");
        std::fs::create_dir_all(&personal).unwrap();
        let personal_db = personal.join("ember.db");
        // Dangling symlink DB -> personal db (target does not exist yet).
        let link_db = base.join("link.db");
        std::os::unix::fs::symlink(&personal_db, &link_db).unwrap();
        let cfg = SecurityConfig {
            data_dir: base.join(".ember-security"),
            db_path: link_db,
            settings_path: base.join(".ember-security/settings.json"),
        };
        assert_eq!(
            assert_mode_separation_with_cwd(&personal, &personal_db, &cfg, &base)
                .unwrap_err()
                .code(),
            "MODE_SEPARATION_VIOLATED"
        );
        // `link/../x`: `..` pops the symlink target's parent, not the
        // lexical parent — physical resolution.
        let deep = base.join("elsewhere/deep");
        std::fs::create_dir_all(&deep).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&deep, &link).unwrap();
        let resolved = canonicalize_existing_prefix(&link.join("../x"), &base).unwrap();
        assert_eq!(resolved, base.join("elsewhere/x"));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_missing_then_dotdot_reentry_resolves_physically() {
        // Round-2 residual: `$H/missing/../linkP/sec` must still follow
        // `linkP` when `missing` does not exist yet. The pre-fix lexical
        // tail resolved this to `$H/linkP/sec` and missed the overlap.
        let td = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(td.path()).unwrap();
        let personal = base.join(".ember");
        std::fs::create_dir_all(&personal).unwrap();
        let link_p = base.join("linkP");
        std::os::unix::fs::symlink(&personal, &link_p).unwrap();
        let spellings = [
            base.join("missing/../linkP/sec"),
            base.join("a/b/../../linkP/sec"),
            base.join("missing/sub/../../linkP/sec"),
        ];
        for spelling in spellings {
            let resolved = canonicalize_existing_prefix(&spelling, &base).unwrap();
            assert_eq!(resolved, personal.join("sec"), "{spelling:?}");
            let cfg = SecurityConfig {
                data_dir: spelling.clone(),
                db_path: base.join(".ember-security/security.db"),
                settings_path: base.join(".ember-security/settings.json"),
            };
            assert_eq!(
                assert_mode_separation_with_cwd(&personal, &personal.join("ember.db"), &cfg, &base)
                    .unwrap_err()
                    .code(),
                "MODE_SEPARATION_VIOLATED",
                "{spelling:?}"
            );
        }
        // Legitimate re-entry landing outside personal stays allowed.
        let ok = canonicalize_existing_prefix(&base.join("missing/../other"), &base).unwrap();
        assert_eq!(ok, base.join("other"));
    }

    #[cfg(unix)]
    #[test]
    fn canonical_settings_symlink_cross_pair_refused() {
        // Personal settings.json symlink -> the personal DB file location
        // spelled via the security settings path must refuse even when
        // both roots are lexically disjoint.
        let td = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(td.path()).unwrap();
        let personal = base.join(".ember");
        let outside = base.join("outside");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let personal_db = outside.join("ember.db");
        // Security settings path resolves (via symlink) onto personal DB.
        let sec_settings_link = base.join("sec3-settings.json");
        std::os::unix::fs::symlink(&personal_db, &sec_settings_link).unwrap();
        let cfg = SecurityConfig {
            data_dir: base.join("sec3"),
            db_path: base.join("sec3/security.db"),
            settings_path: sec_settings_link,
        };
        assert_eq!(
            assert_mode_separation_with_cwd(&personal, &personal_db, &cfg, &base)
                .unwrap_err()
                .code(),
            "MODE_SEPARATION_VIOLATED"
        );
    }
}
