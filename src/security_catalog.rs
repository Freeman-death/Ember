//! Curated tool catalog + compatibility manifest (P6 M1, P6-02; `docs/P6.md`
//! §5.2). Foundations only: this module parses catalog data and verifies
//! locally supplied artifact bytes against pins. It installs nothing, fetches
//! nothing, and executes nothing — there is intentionally no install/update
//! API anywhere in the security surface.
//!
//! Trust model: a catalog entry is *data*. Parsing is fail-closed
//! (`deny_unknown_fields` at every level, closed vocabularies, bounded
//! sizes) but parse-valid is not wrapper-eligible: an entry that declares
//! `network`, or whose `review_status` is not `approved`, parses fine (so
//! import-only use and audit history keep working) yet
//! [`CatalogEntry::is_wrapper_eligible`] is false. Pin verification is a
//! pure digest comparison over bytes the caller supplies; callers in later
//! milestones must verify the exact bytes/FD they execute (no TOCTOU gap).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Deserialize;

use crate::security::SecurityDb;
use crate::workflow::sha256_hex;

pub const CATALOG_SCHEMA_VERSION: u64 = 1;
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_STRING_LEN: usize = 256;
const MAX_TOOL_ID_LEN: usize = 64;
const MAX_VERSION_LEN: usize = 64;
const MAX_WALL_CLOCK_SECS: u64 = 86_400;
const MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_OUTPUT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILE_COUNT: u64 = 1_000_000;

/// Closed permission vocabulary (§5.2: approved entries run with
/// `network = none`; a `network`-declaring entry stays import-only).
pub const PERMISSION_VOCABULARY_V1: [&str; 4] = [
    "filesystem_read",
    "filesystem_write",
    "process_execution",
    "network",
];

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("tool catalog missing")]
    Missing,
    #[error("tool catalog malformed: {0}")]
    Malformed(String),
    #[error("tool catalog missing field: {0}")]
    MissingField(String),
    #[error("tool catalog unsupported field: {0}")]
    UnsupportedField(String),
    #[error("tool catalog unsupported schema version: {0}")]
    UnsupportedSchema(u64),
    #[error("tool catalog entry invalid: {0}")]
    InvalidEntry(String),
    #[error("tool catalog pin mismatch")]
    PinMismatch,
    #[error("tool catalog pin revoked")]
    PinRevoked,
    #[error("tool catalog tool not found: {0}")]
    ToolNotFound(String),
    #[error("security store: {0}")]
    Database(String),
}

impl CatalogError {
    pub fn code(&self) -> &'static str {
        match self {
            CatalogError::Missing => "CATALOG_MISSING",
            CatalogError::Malformed(_) => "CATALOG_MALFORMED",
            CatalogError::MissingField(_) => "CATALOG_MISSING_FIELD",
            CatalogError::UnsupportedField(_) => "CATALOG_UNSUPPORTED_FIELD",
            CatalogError::UnsupportedSchema(_) => "CATALOG_UNSUPPORTED_SCHEMA",
            CatalogError::InvalidEntry(_) => "CATALOG_ENTRY_INVALID",
            CatalogError::PinMismatch => "CATALOG_PIN_MISMATCH",
            CatalogError::PinRevoked => "CATALOG_PIN_REVOKED",
            CatalogError::ToolNotFound(_) => "CATALOG_TOOL_NOT_FOUND",
            CatalogError::Database(_) => "SECURITY_STORE_ERROR",
        }
    }

    pub fn next_action(&self) -> &'static str {
        match self {
            CatalogError::Missing => {
                "supply a catalog manifest (schema_version 1) via the reviewed release path"
            }
            CatalogError::PinMismatch | CatalogError::PinRevoked => {
                "use the exact catalog-pinned artifact, or revise the catalog \
                 through review; import-only use is unaffected"
            }
            CatalogError::ToolNotFound(_) => {
                "check the tool_id against the catalog; no entry means no wrapper run"
            }
            _ => "fix the catalog manifest and retry; nothing was installed or executed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewStatus {
    Approved,
    Superseded,
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceLimits {
    pub wall_clock_secs: u64,
    pub memory_bytes: u64,
    pub output_bytes: u64,
    pub file_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compatibility {
    pub security_schema_version: u64,
    pub adapter_versions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogEntry {
    pub tool_id: String,
    pub display_name: String,
    pub source: String,
    pub version: String,
    pub digest: String,
    pub license: String,
    pub declared_permissions: Vec<String>,
    pub approved_formats: Vec<String>,
    pub resource_limits: ResourceLimits,
    pub compatibility: Compatibility,
    pub review_status: ReviewStatus,
    pub reviewed_at: i64,
    pub rollback_to: Option<String>,
}

impl CatalogEntry {
    /// Wrapper eligibility is stricter than parse-validity: only an
    /// approved, network-free entry may ever back a wrapper run (M4).
    pub fn is_wrapper_eligible(&self) -> bool {
        self.review_status == ReviewStatus::Approved
            && !self.declared_permissions.iter().any(|p| p == "network")
    }

    pub fn is_compatible_with_schema(&self, security_schema_version: u64) -> bool {
        self.compatibility.security_schema_version == security_schema_version
    }

    /// The previous pin this entry rolls back to (same `tool_id`), when the
    /// catalog still carries it.
    pub fn rollback_entry<'a>(&self, catalog: &'a ValidatedCatalog) -> Option<&'a CatalogEntry> {
        let digest = self.rollback_to.as_deref()?;
        catalog
            .entries
            .iter()
            .find(|e| e.tool_id == self.tool_id && e.digest == digest)
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedCatalog {
    catalog_version: String,
    entries: Vec<CatalogEntry>,
}

impl ValidatedCatalog {
    pub fn catalog_version(&self) -> &str {
        &self.catalog_version
    }
    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }
    pub fn entry(&self, tool_id: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|e| e.tool_id == tool_id)
    }
    pub fn entries_for(&self, tool_id: &str) -> Vec<&CatalogEntry> {
        self.entries
            .iter()
            .filter(|e| e.tool_id == tool_id)
            .collect()
    }
    /// The single current (approved) pin for a tool, when one exists.
    /// The parser guarantees at most one approved entry per `tool_id`.
    pub fn current_entry(&self, tool_id: &str) -> Option<&CatalogEntry> {
        self.entries
            .iter()
            .find(|e| e.tool_id == tool_id && e.review_status == ReviewStatus::Approved)
    }
}

// ---------------------------------------------------------------------------
// Raw schema (deny_unknown_fields everywhere: unknown = refused, §5.2)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    schema_version: u64,
    catalog_version: String,
    entries: Vec<RawEntry>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    tool_id: String,
    display_name: String,
    source: String,
    version: String,
    digest: String,
    license: String,
    declared_permissions: Vec<String>,
    approved_formats: Vec<String>,
    resource_limits: RawLimits,
    compatibility: RawCompat,
    review_status: String,
    reviewed_at: i64,
    rollback_to: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    wall_clock_secs: u64,
    memory_bytes: u64,
    output_bytes: u64,
    file_count: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCompat {
    security_schema_version: u64,
    adapter_versions: Vec<String>,
}

fn invalid(msg: impl Into<String>) -> CatalogError {
    CatalogError::InvalidEntry(msg.into())
}

fn check_string(field: &str, value: &str, max: usize) -> Result<(), CatalogError> {
    if value.is_empty() {
        return Err(invalid(format!("{field} must be non-empty")));
    }
    if value.len() > max {
        return Err(invalid(format!("{field} exceeds {max} bytes")));
    }
    if value.chars().any(|c| c.is_control()) {
        return Err(invalid(format!("{field} contains control characters")));
    }
    Ok(())
}

fn check_digest(value: &str) -> Result<(), CatalogError> {
    let ok = value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !ok {
        return Err(invalid(
            "digest must be 64 lowercase hex characters (SHA-256)",
        ));
    }
    Ok(())
}

fn check_unique_nonempty(field: &str, values: &[String], max: usize) -> Result<(), CatalogError> {
    if values.is_empty() {
        return Err(invalid(format!("{field} must be non-empty")));
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for v in values {
        check_string(field, v, max)?;
        if !seen.insert(v.as_str()) {
            return Err(invalid(format!("{field} contains duplicate {v:?}")));
        }
    }
    Ok(())
}

fn validate_entry(raw: &RawEntry) -> Result<CatalogEntry, CatalogError> {
    check_string("tool_id", &raw.tool_id, MAX_TOOL_ID_LEN)?;
    let id_ok = raw
        .tool_id
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
        && raw
            .tool_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !id_ok {
        return Err(invalid(
            "tool_id must start alphanumeric and contain only [a-zA-Z0-9._-]",
        ));
    }
    check_string("display_name", &raw.display_name, MAX_STRING_LEN)?;
    check_string("source", &raw.source, MAX_STRING_LEN)?;
    check_string("version", &raw.version, MAX_VERSION_LEN)?;
    check_string("license", &raw.license, MAX_STRING_LEN)?;
    check_digest(&raw.digest)?;
    if raw.reviewed_at <= 0 {
        return Err(invalid("reviewed_at must be a positive unix timestamp"));
    }
    check_unique_nonempty(
        "declared_permissions",
        &raw.declared_permissions,
        MAX_STRING_LEN,
    )?;
    for perm in &raw.declared_permissions {
        if !PERMISSION_VOCABULARY_V1.contains(&perm.as_str()) {
            return Err(invalid(format!(
                "declared_permissions contains unknown permission {perm:?}"
            )));
        }
    }
    check_unique_nonempty("approved_formats", &raw.approved_formats, MAX_STRING_LEN)?;
    check_unique_nonempty(
        "adapter_versions",
        &raw.compatibility.adapter_versions,
        MAX_VERSION_LEN,
    )
    .or_else(|e| {
        // An empty adapter list is legitimate pre-adapter (M1);
        // duplicates/empties inside a non-empty list still refuse.
        if raw.compatibility.adapter_versions.is_empty() {
            Ok(())
        } else {
            Err(e)
        }
    })?;
    if raw.compatibility.security_schema_version == 0 {
        return Err(invalid(
            "compatibility.security_schema_version must be >= 1",
        ));
    }
    let limits = &raw.resource_limits;
    let bounded = |field: &str, v: u64, max: u64| -> Result<(), CatalogError> {
        if v == 0 || v > max {
            return Err(invalid(format!(
                "resource_limits.{field} out of bounds: {v}"
            )));
        }
        Ok(())
    };
    bounded(
        "wall_clock_secs",
        limits.wall_clock_secs,
        MAX_WALL_CLOCK_SECS,
    )?;
    bounded("memory_bytes", limits.memory_bytes, MAX_MEMORY_BYTES)?;
    bounded("output_bytes", limits.output_bytes, MAX_OUTPUT_BYTES)?;
    bounded("file_count", limits.file_count, MAX_FILE_COUNT)?;
    if let Some(rb) = &raw.rollback_to {
        check_digest(rb)?;
        if rb == &raw.digest {
            return Err(invalid("rollback_to must not reference the entry itself"));
        }
    }
    let review_status = match raw.review_status.as_str() {
        "approved" => ReviewStatus::Approved,
        "superseded" => ReviewStatus::Superseded,
        "revoked" => ReviewStatus::Revoked,
        other => {
            return Err(invalid(format!(
                "review_status {other:?} is not approved/superseded/revoked"
            )))
        }
    };
    Ok(CatalogEntry {
        tool_id: raw.tool_id.clone(),
        display_name: raw.display_name.clone(),
        source: raw.source.clone(),
        version: raw.version.clone(),
        digest: raw.digest.clone(),
        license: raw.license.clone(),
        declared_permissions: raw.declared_permissions.clone(),
        approved_formats: raw.approved_formats.clone(),
        resource_limits: ResourceLimits {
            wall_clock_secs: limits.wall_clock_secs,
            memory_bytes: limits.memory_bytes,
            output_bytes: limits.output_bytes,
            file_count: limits.file_count,
        },
        compatibility: Compatibility {
            security_schema_version: raw.compatibility.security_schema_version,
            adapter_versions: raw.compatibility.adapter_versions.clone(),
        },
        review_status,
        reviewed_at: raw.reviewed_at,
        rollback_to: raw.rollback_to.clone(),
    })
}

/// Parse + validate catalog bytes. Fail-closed: any malformed, unknown,
/// missing, duplicated, or semantically invalid content refuses the whole
/// catalog — a partially trusted catalog is never returned.
pub fn parse_catalog_bytes(bytes: &[u8]) -> Result<ValidatedCatalog, CatalogError> {
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err(CatalogError::Malformed("catalog exceeds 1 MiB".into()));
    }
    let raw: RawCatalog = serde_json::from_slice(bytes).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("unknown field") {
            CatalogError::UnsupportedField(msg)
        } else if msg.contains("missing field") {
            CatalogError::MissingField(msg)
        } else {
            CatalogError::Malformed(msg)
        }
    })?;
    if raw.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(CatalogError::UnsupportedSchema(raw.schema_version));
    }
    check_string("catalog_version", &raw.catalog_version, MAX_VERSION_LEN)?;
    if raw.entries.len() > MAX_ENTRIES {
        return Err(invalid(format!("entries exceeds {MAX_ENTRIES} entries")));
    }
    let mut entries: Vec<CatalogEntry> = Vec::with_capacity(raw.entries.len());
    for r in &raw.entries {
        entries.push(validate_entry(r)?);
    }
    // Uniqueness: (tool_id, version) and (tool_id, digest) are pins.
    let mut by_tool_version: HashSet<(&str, &str)> = HashSet::new();
    let mut by_tool_digest: HashSet<(&str, &str)> = HashSet::new();
    let mut approved_count: HashMap<&str, usize> = HashMap::new();
    for e in &entries {
        if !by_tool_version.insert((e.tool_id.as_str(), e.version.as_str())) {
            return Err(invalid(format!(
                "duplicate tool_id+version pin {} {}",
                e.tool_id, e.version
            )));
        }
        if !by_tool_digest.insert((e.tool_id.as_str(), e.digest.as_str())) {
            return Err(invalid(format!(
                "duplicate tool_id+digest pin {} {}",
                e.tool_id, e.digest
            )));
        }
        if e.review_status == ReviewStatus::Approved {
            let n = approved_count.entry(e.tool_id.as_str()).or_insert(0);
            *n += 1;
            if *n > 1 {
                return Err(invalid(format!(
                    "multiple approved entries for tool_id {} (current pin is ambiguous)",
                    e.tool_id
                )));
            }
        }
    }
    // Rollback references must resolve within the same tool, acyclically.
    let by_key: HashMap<(&str, &str), &CatalogEntry> = entries
        .iter()
        .map(|e| ((e.tool_id.as_str(), e.digest.as_str()), e))
        .collect();
    for e in &entries {
        let Some(rb) = &e.rollback_to else { continue };
        if !by_key.contains_key(&(e.tool_id.as_str(), rb.as_str())) {
            return Err(invalid(format!(
                "rollback_to for {} {} does not resolve to an entry for the same tool_id",
                e.tool_id, e.version
            )));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur: &CatalogEntry = e;
        loop {
            if !seen.insert(cur.digest.as_str()) {
                return Err(invalid("rollback_to chain contains a cycle"));
            }
            match &cur.rollback_to {
                Some(next) => {
                    cur = by_key
                        .get(&(cur.tool_id.as_str(), next.as_str()))
                        .ok_or_else(|| {
                            invalid(format!(
                                "rollback_to for {} {} does not resolve to an entry for the same tool_id",
                                cur.tool_id, cur.version
                            ))
                        })?;
                }
                None => break,
            }
        }
    }
    Ok(ValidatedCatalog {
        catalog_version: raw.catalog_version,
        entries,
    })
}

/// Load + validate a catalog file. The file must be a regular file
/// (symlinks refused), mirroring the scope-manifest loader.
pub fn load_catalog(path: &Path) -> Result<ValidatedCatalog, CatalogError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CatalogError::Missing
        } else {
            CatalogError::Malformed(format!("cannot stat catalog: {e}"))
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CatalogError::Malformed(
            "catalog must be a regular file (symlinks refused)".into(),
        ));
    }
    if meta.len() > MAX_CATALOG_BYTES {
        return Err(CatalogError::Malformed("catalog exceeds 1 MiB".into()));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| CatalogError::Malformed(format!("cannot read catalog: {e}")))?;
    parse_catalog_bytes(&bytes)
}

// ---------------------------------------------------------------------------
// Pin verification
// ---------------------------------------------------------------------------

/// Outcome of verifying supplied artifact bytes against the catalog.
/// `OutOfDate` is a *warning* verdict (digest matches a superseded pin):
/// import-only use proceeds, wrapper runs (M4) must treat it as fatal per
/// `docs/P6.md` §6. `Refused` always carries a stable diagnostic code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinVerdict {
    Verified {
        tool_id: String,
        version: String,
        digest: String,
    },
    OutOfDate {
        tool_id: String,
        matched_version: String,
        matched_digest: String,
        current_version: Option<String>,
        current_digest: Option<String>,
    },
    Refused {
        code: &'static str,
        tool_id: String,
        expected_digest: Option<String>,
        actual_digest: String,
    },
}

impl PinVerdict {
    /// Stable diagnostic code for refusal/warning records; `None` when the
    /// pin verified cleanly.
    pub fn diagnostic_code(&self) -> Option<&'static str> {
        match self {
            PinVerdict::Verified { .. } => None,
            PinVerdict::OutOfDate { .. } => Some("CATALOG_PIN_SUPERSEDED"),
            PinVerdict::Refused { code, .. } => Some(code),
        }
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, PinVerdict::Refused { .. })
    }
}

/// Pure pin check over caller-supplied bytes. Precedence:
/// revoked-match > current-match > superseded-match > mismatch.
pub fn verify_pin(catalog: &ValidatedCatalog, tool_id: &str, artifact_bytes: &[u8]) -> PinVerdict {
    let actual = sha256_hex(artifact_bytes);
    let candidates = catalog.entries_for(tool_id);
    if candidates.is_empty() {
        return PinVerdict::Refused {
            code: "CATALOG_TOOL_NOT_FOUND",
            tool_id: tool_id.to_string(),
            expected_digest: None,
            actual_digest: actual,
        };
    }
    let current = catalog.current_entry(tool_id);
    let expected_current = current.map(|e| e.digest.clone());
    for e in &candidates {
        if e.digest == actual && e.review_status == ReviewStatus::Revoked {
            return PinVerdict::Refused {
                code: "CATALOG_PIN_REVOKED",
                tool_id: tool_id.to_string(),
                expected_digest: Some(e.digest.clone()),
                actual_digest: actual,
            };
        }
    }
    if let Some(cur) = current {
        if cur.digest == actual {
            return PinVerdict::Verified {
                tool_id: tool_id.to_string(),
                version: cur.version.clone(),
                digest: cur.digest.clone(),
            };
        }
    }
    for e in &candidates {
        if e.digest == actual && e.review_status == ReviewStatus::Superseded {
            return PinVerdict::OutOfDate {
                tool_id: tool_id.to_string(),
                matched_version: e.version.clone(),
                matched_digest: e.digest.clone(),
                current_version: current.map(|c| c.version.clone()),
                current_digest: current.map(|c| c.digest.clone()),
            };
        }
    }
    PinVerdict::Refused {
        code: "CATALOG_PIN_MISMATCH",
        tool_id: tool_id.to_string(),
        expected_digest: expected_current,
        actual_digest: actual,
    }
}

/// Verify and record the outcome in the security store (refusals and
/// out-of-date warnings only; digests/ids/timestamps, never artifact
/// content). A recording failure refuses closed as
/// [`CatalogError::Database`] even when the verdict itself was a warning.
pub fn verify_and_record(
    db: &SecurityDb,
    catalog: &ValidatedCatalog,
    tool_id: &str,
    artifact_bytes: &[u8],
    at_unix: i64,
) -> Result<PinVerdict, CatalogError> {
    let verdict = verify_pin(catalog, tool_id, artifact_bytes);
    if let Some(code) = verdict.diagnostic_code() {
        let expected: Option<String> = match &verdict {
            PinVerdict::Refused {
                expected_digest, ..
            } => expected_digest.clone(),
            PinVerdict::OutOfDate { current_digest, .. } => current_digest.clone(),
            PinVerdict::Verified { .. } => None,
        };
        let actual = match &verdict {
            PinVerdict::Refused { actual_digest, .. } => actual_digest.clone(),
            PinVerdict::OutOfDate { matched_digest, .. } => matched_digest.clone(),
            PinVerdict::Verified { digest, .. } => digest.clone(),
        };
        db.record_catalog_diagnostic(
            code,
            tool_id,
            expected.as_deref(),
            &actual,
            catalog.catalog_version(),
            at_unix,
        )
        .map_err(|e| CatalogError::Database(e.to_string()))?;
    }
    Ok(verdict)
}
