//! `ember update` — self-update from GitHub releases.
//!
//! Design (see card t_102c6c4d for the recorded decisions):
//! - HTTP uses the existing `reqwest` 0.12 dep (rustls) — no new HTTP crate.
//! - SHA-256 via `sha2`, tar.gz via `tar` + `flate2` (pure-Rust `rust_backend`);
//!   both were absent from the lockfile and are required for checksum verify
//!   and extraction. Hand-rolled crypto / gzip was rejected.
//! - The sync core ([`plan_update`], [`install_downloaded`],
//!   [`execute_update_with_downloader`]) takes injected downloads/smoke checks,
//!   so tests never touch the network. [`run_update_cli`] is the thin async
//!   reqwest shell used by the real CLI.
//! - Extraction writes nothing until every tar entry is validated; only a
//!   regular file named exactly `ember` is extracted (`README.md`, shipped in
//!   every release tarball, is skipped; everything else rejects the update).
//! - Install is atomic via `<exe>.update.tmp` + rename, keeping the previous
//!   binary at `<exe>.bak`; failures before the rename leave the running exe
//!   byte-identical, and a failed post-install smoke check restores `.bak`.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const RELEASE_LATEST_URL: &str =
    "https://api.github.com/repos/Freeman-death/Ember/releases/latest";
pub const REPO_SLUG: &str = "Freeman-death/Ember";
const MAX_TAR_ENTRIES: usize = 16;
const MAX_EMBER_BYTES: u64 = 256 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.core[0], self.core[1], self.core[2])?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

/// Parse `v1.2.3`, `1.2.3`, `1.2.3-rc.1`, `1.2.3+build` (build ignored).
pub fn parse_version_tag(tag: &str) -> Result<Version, String> {
    let raw = tag.trim();
    let stripped = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let (core_str, pre_str) = match stripped.split_once('+') {
        Some((c, _build)) => (c, None),
        None => (stripped, None),
    };
    let (core_str, pre_str) = match core_str.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (core_str, pre_str),
    };
    let mut core = [0u64; 3];
    let parts: Vec<&str> = core_str.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "invalid version '{tag}': expected <major>.<minor>.<patch>"
        ));
    }
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid version '{tag}': non-numeric core component '{part}'"
            ));
        }
        core[i] = part
            .parse::<u64>()
            .map_err(|_| format!("invalid version '{tag}': core component too large"))?;
    }
    let mut pre = Vec::new();
    if let Some(p) = pre_str {
        if p.is_empty() {
            return Err(format!("invalid version '{tag}': empty prerelease"));
        }
        for ident in p.split('.') {
            if ident.is_empty() {
                return Err(format!(
                    "invalid version '{tag}': empty prerelease identifier"
                ));
            }
            pre.push(ident.to_string());
        }
    }
    Ok(Version { core, pre })
}

fn compare_pre(a: &[String], b: &[String]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater, // release > prerelease
        (false, true) => Ordering::Less,
        (false, false) => {
            for i in 0..a.len().max(b.len()) {
                let (x, y) = (a.get(i), b.get(i));
                let ord = match (x, y) {
                    (None, Some(_)) => Ordering::Less,
                    (Some(_), None) => Ordering::Greater,
                    (Some(x), Some(y)) => {
                        let (xnum, ynum) = (
                            x.parse::<u64>()
                                .ok()
                                .filter(|_| x.bytes().all(|c| c.is_ascii_digit())),
                            y.parse::<u64>()
                                .ok()
                                .filter(|_| y.bytes().all(|c| c.is_ascii_digit())),
                        );
                        match (xnum, ynum) {
                            (Some(xn), Some(yn)) => xn.cmp(&yn),
                            (Some(_), None) => Ordering::Less, // numeric < alphanumeric
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => x.cmp(y),
                        }
                    }
                    (None, None) => Ordering::Equal,
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        }
    }
}

pub fn compare_versions(a: &Version, b: &Version) -> Ordering {
    a.core
        .cmp(&b.core)
        .then_with(|| compare_pre(&a.pre, &b.pre))
}

// ---------------------------------------------------------------------------
// Platform / release assets
// ---------------------------------------------------------------------------

pub fn platform_target(os: &str, arch: &str) -> Result<&'static str, String> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("macos-arm64"),
        ("linux", "x86_64") => Ok("linux-x86_64"),
        _ => Err(format!(
            "unsupported platform {os}-{arch}: ember releases are built only for \
             macos-arm64 and linux-x86_64; download a release manually from \
             https://github.com/{REPO_SLUG}/releases"
        )),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedAssets {
    pub tarball_name: String,
    pub tarball_url: String,
    pub checksum_name: String,
    pub checksum_url: String,
}

/// Exact-name asset selection per scripts/release.sh naming. Both the
/// platform tarball and its `.sha256` must exist.
pub fn select_assets(
    release: &Release,
    version: &str,
    target: &str,
) -> Result<SelectedAssets, String> {
    let tarball_name = format!("ember-{version}-{target}.tar.gz");
    let checksum_name = format!("{tarball_name}.sha256");
    let find = |name: &str| -> Result<&ReleaseAsset, String> {
        let mut hits = release.assets.iter().filter(|a| a.name == name);
        match (hits.next(), hits.next()) {
            (Some(asset), None) => Ok(asset),
            (Some(_), Some(_)) => Err(format!("release v{version} has duplicate asset '{name}'")),
            (None, _) => Err(format!(
                "release v{version} has no asset '{name}' (assets present: {}); nothing was downloaded or installed",
                release
                    .assets
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    };
    let tarball = find(&tarball_name)?;
    let checksum = find(&checksum_name)?;
    Ok(SelectedAssets {
        tarball_name,
        tarball_url: tarball.browser_download_url.clone(),
        checksum_name,
        checksum_url: checksum.browser_download_url.clone(),
    })
}

// ---------------------------------------------------------------------------
// Checksum
// ---------------------------------------------------------------------------

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("{digest:x}")
}

/// Parse a release.sh `.sha256` file: `<64hex>  <bare-filename>` per line.
/// Exactly one non-empty line; the filename (with optional `*` binary marker)
/// must match when present.
pub fn parse_sha256_file(text: &str, expected_filename: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 1 {
        return Err(format!(
            "checksum file for {expected_filename} must contain exactly one line, found {}",
            lines.len()
        ));
    }
    let tokens: Vec<&str> = lines[0].split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 2 {
        return Err(format!(
            "malformed checksum file for {expected_filename}: '{}'",
            lines[0].trim()
        ));
    }
    let hex = tokens[0];
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "malformed checksum '{hex}' in checksum file for {expected_filename}"
        ));
    }
    if tokens.len() == 2 {
        let name = tokens[1].trim_start_matches('*');
        if name != expected_filename {
            return Err(format!(
                "checksum file is for '{name}', expected a checksum of '{expected_filename}'"
            ));
        }
    }
    Ok(hex.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Tar extraction guard
// ---------------------------------------------------------------------------

/// Validate a release tarball and return the bytes of the sole `ember`
/// regular file. Writes nothing. Rejects absolute/`..`/subdir paths,
/// symlinks and every other entry type, duplicates, and missing `ember`.
pub fn extract_ember(tar_gz: &[u8]) -> Result<Vec<u8>, String> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(tar_gz));
    let mut archive = tar::Archive::new(decoder);
    let mut ember: Option<Vec<u8>> = None;
    let mut count = 0usize;
    let entries = archive
        .entries()
        .map_err(|e| format!("invalid tarball (cannot list entries): {e}"))?;
    for entry in entries {
        count += 1;
        if count > MAX_TAR_ENTRIES {
            return Err(format!(
                "tarball has more than {MAX_TAR_ENTRIES} entries; refusing"
            ));
        }
        let entry = entry.map_err(|e| format!("invalid tarball entry: {e}"))?;
        let header = entry.header();
        let entry_type = header.entry_type();
        let raw_path = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("tar entry with unreadable path: {e}"))?;
        if entry_type == tar::EntryType::Regular {
            match raw_path.as_str() {
                "ember" => {
                    if ember.is_some() {
                        return Err("tarball contains duplicate 'ember' entries; refusing".into());
                    }
                    let header_size = header
                        .size()
                        .map_err(|e| format!("tarball 'ember' entry has unreadable size: {e}"))?;
                    if header_size > MAX_EMBER_BYTES {
                        return Err(format!(
                            "tarball 'ember' entry is implausibly large ({header_size} bytes)"
                        ));
                    }
                    let mut bytes = Vec::new();
                    entry
                        .take(MAX_EMBER_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|e| format!("failed to read 'ember' from tarball: {e}"))?;
                    if bytes.len() as u64 > MAX_EMBER_BYTES {
                        return Err("'ember' entry exceeds size limit; refusing".into());
                    }
                    ember = Some(bytes);
                }
                // Shipped by scripts/release.sh alongside the binary; never extracted.
                "README.md" => {}
                other => {
                    return Err(format!(
                        "refusing to extract unexpected tar entry '{other}': only a regular file named exactly 'ember' is accepted"
                    ));
                }
            }
        } else if entry_type == tar::EntryType::Directory && (raw_path == "." || raw_path == "./") {
            // Harmless container entry emitted by some tar versions.
        } else {
            return Err(format!(
                "refusing tar entry '{raw_path}' of non-regular type {entry_type:?}: only a regular file named exactly 'ember' is accepted"
            ));
        }
    }
    ember.ok_or_else(|| "tarball contains no regular file named 'ember'; refusing".to_string())
}

// ---------------------------------------------------------------------------
// Decision / plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    CheckOnly,
    UpToDate,
    InstallNewer,
    InstallForced,
    RefuseDowngrade,
}

/// --check wins over --force. Without --force an older latest is a refused
/// downgrade; with --force, equal (repair) and older (downgrade) install.
pub fn decide(current: &Version, latest: &Version, check: bool, force: bool) -> Decision {
    if check {
        return Decision::CheckOnly;
    }
    match compare_versions(current, latest) {
        Ordering::Less => Decision::InstallNewer,
        Ordering::Equal => {
            if force {
                Decision::InstallForced
            } else {
                Decision::UpToDate
            }
        }
        Ordering::Greater => {
            if force {
                Decision::InstallForced
            } else {
                Decision::RefuseDowngrade
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePlan {
    Check {
        current: String,
        latest: String,
        target: String,
        update_available: bool,
        latest_is_older: bool,
    },
    UpToDate {
        current: String,
        latest: String,
    },
    RefuseDowngrade {
        current: String,
        latest: String,
    },
    Install {
        current: String,
        latest: String,
        target: String,
        forced: bool,
        assets: SelectedAssets,
    },
}

pub fn refusal_message(current: &str, latest: &str) -> String {
    format!(
        "refusing to downgrade ember {current} to older release {latest}; \
         if you really want the older version, re-run with --force"
    )
}

pub fn plan_update(
    current_version: &str,
    os: &str,
    arch: &str,
    release_json: &str,
    check: bool,
    force: bool,
) -> Result<UpdatePlan, String> {
    let current = parse_version_tag(current_version)
        .map_err(|e| format!("cannot parse current version: {e}"))?;
    let release: Release = serde_json::from_str(release_json)
        .map_err(|e| format!("invalid GitHub release response: {e}"))?;
    if release.draft {
        return Err(format!(
            "latest release {} is a draft; refusing",
            release.tag_name
        ));
    }
    let latest = parse_version_tag(&release.tag_name)
        .map_err(|e| format!("cannot parse release tag '{}': {e}", release.tag_name))?;
    let target = platform_target(os, arch)?;
    let ord = compare_versions(&current, &latest);
    Ok(match decide(&current, &latest, check, force) {
        Decision::CheckOnly => UpdatePlan::Check {
            current: current.to_string(),
            latest: latest.to_string(),
            target: target.to_string(),
            update_available: ord == Ordering::Less,
            latest_is_older: ord == Ordering::Greater,
        },
        Decision::UpToDate => UpdatePlan::UpToDate {
            current: current.to_string(),
            latest: latest.to_string(),
        },
        Decision::RefuseDowngrade => UpdatePlan::RefuseDowngrade {
            current: current.to_string(),
            latest: latest.to_string(),
        },
        Decision::InstallNewer | Decision::InstallForced => {
            let forced = ord != Ordering::Less;
            let assets = select_assets(&release, &latest.to_string(), target)?;
            UpdatePlan::Install {
                current: current.to_string(),
                latest: latest.to_string(),
                target: target.to_string(),
                forced,
                assets,
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Atomic install
// ---------------------------------------------------------------------------

pub fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn fsync_dir_best_effort(dir: &Path) {
    if let Ok(f) = std::fs::File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Remove any stale staging file (including a planted symlink, which
/// `remove_file` unlinks rather than follows) so the next create is fresh.
fn prepare_fresh_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::remove_file(path)
            .map_err(|e| format!("failed to remove stale {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to stat {}: {e}", path.display())),
    }
}

/// Install `new_bytes` over `exe` atomically: write `<exe>.update.tmp`,
/// chmod +x, fsync, smoke-check the tmp binary, back the current exe up to
/// `<exe>.bak`, rename over `exe`, then smoke-check the installed exe and
/// restore `.bak` on failure. `smoke` receives (path, expected_version).
pub fn install_new_binary(
    exe: &Path,
    new_bytes: &[u8],
    expected_version: &str,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(exe)
        .map_err(|e| format!("cannot stat current executable {}: {e}", exe.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{} is a symlink; refusing to replace it — resolve the link or reinstall ember manually",
            exe.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "{} is not a regular file; refusing to replace it",
            exe.display()
        ));
    }
    let parent = exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("executable {} has no parent directory", exe.display()))?;
    let tmp = sibling_with_suffix(exe, ".update.tmp");
    let bak = sibling_with_suffix(exe, ".bak");
    let bak_tmp = sibling_with_suffix(exe, ".bak.tmp");
    let cleanup_tmp = |tmp: &Path| {
        let _ = std::fs::remove_file(tmp);
    };
    let perm_hint = format!(
        "cannot write {}: the directory must be writable by this user (ember does not use sudo — \
         fix permissions or reinstall manually from https://github.com/{REPO_SLUG}/releases)",
        parent.display()
    );

    // Write the new binary beside the exe, then fsync before any rename.
    prepare_fresh_file(&tmp)?;
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("{perm_hint} ({e}); nothing was changed"))?;
        f.write_all(new_bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| {
                format!(
                    "failed to write {}: {e}; nothing was changed",
                    tmp.display()
                )
            })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| {
            format!(
                "failed to chmod {}: {e}; nothing was changed",
                tmp.display()
            )
        })?;
    }

    // Smoke-check the staged binary before touching the installed one.
    if let Err(e) = smoke(&tmp, expected_version) {
        cleanup_tmp(&tmp);
        return Err(format!(
            "downloaded ember {expected_version} failed its pre-install smoke check ({e}); \
             current binary is unchanged"
        ));
    }

    // Back up the current binary (replacing any old .bak) before the rename.
    let backup_result = (|| -> Result<(), String> {
        prepare_fresh_file(&bak_tmp)?;
        std::fs::copy(exe, &bak_tmp)
            .map_err(|e| format!("failed to back up current binary: {e}"))?;
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&bak_tmp) {
            f.sync_all()
                .map_err(|e| format!("failed to sync backup: {e}"))?;
        }
        std::fs::rename(&bak_tmp, &bak)
            .map_err(|e| format!("failed to save backup {}: {e}", bak.display()))
    })();
    if let Err(e) = backup_result {
        let _ = std::fs::remove_file(&bak_tmp);
        cleanup_tmp(&tmp);
        return Err(format!("{e}; current binary is unchanged"));
    }

    // Atomic replace.
    if let Err(e) = std::fs::rename(&tmp, exe) {
        cleanup_tmp(&tmp);
        return Err(format!(
            "failed to install {} over {}: {e}; current binary is unchanged (backup at {})",
            tmp.display(),
            exe.display(),
            bak.display()
        ));
    }
    fsync_dir_best_effort(parent);

    // Post-install smoke check; restore the backup on failure.
    if let Err(e) = smoke(exe, expected_version) {
        let restore_tmp = sibling_with_suffix(exe, ".update.tmp");
        let restored = prepare_fresh_file(&restore_tmp)
            .and_then(|()| {
                std::fs::copy(&bak, &restore_tmp)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
            .and_then(|()| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &restore_tmp,
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
                std::fs::rename(&restore_tmp, exe).map_err(|e| e.to_string())
            });
        if restored.is_err() {
            let _ = std::fs::remove_file(&restore_tmp);
            return Err(format!(
                "installed ember {expected_version} failed its smoke check ({e}) AND restoring {} failed; \
                 the previous binary is preserved at {} — restore it manually",
                exe.display(),
                bak.display()
            ));
        }
        fsync_dir_best_effort(parent);
        return Err(format!(
            "installed ember {expected_version} failed its smoke check ({e}); \
             previous binary restored from {}",
            bak.display()
        ));
    }
    Ok(())
}

/// Verify checksum, extract `ember`, and install. `tarball_name` comes from
/// the release plan (never from the downloaded `.sha256` file itself), and
/// nothing in `exe`'s directory is touched until the checksum has passed
/// and extraction has succeeded.
pub fn install_downloaded(
    exe: &Path,
    latest_version: &str,
    tarball_name: &str,
    tarball_bytes: &[u8],
    checksum_text: &[u8],
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let text = std::str::from_utf8(checksum_text).map_err(|_| {
        "downloaded .sha256 asset is not valid UTF-8; nothing was installed".to_string()
    })?;
    let expected = parse_sha256_file(text, tarball_name)?;
    let actual = sha256_hex(tarball_bytes);
    if actual != expected {
        return Err(format!(
            "checksum mismatch: expected sha256 {expected} for {tarball_name} but downloaded \
             artifact hashes to {actual}; refusing to install (nothing was changed)"
        ));
    }
    let ember_bytes = extract_ember(tarball_bytes)?;
    install_new_binary(exe, &ember_bytes, latest_version, smoke)
}

// ---------------------------------------------------------------------------
// Sync orchestration over injected downloads (used by tests)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    CheckUpdateAvailable,
    CheckUpToDate,
    CheckLatestOlder,
    UpToDate,
    Installed,
    InstalledForced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub current_version: String,
    pub latest_version: String,
    pub target: String,
    pub action: Action,
}

/// Inputs for [`execute_update_with_downloader`] besides the injected
/// downloader/smoke closures.
pub struct ExecuteParams<'a> {
    pub current_version: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    pub exe: &'a Path,
    pub release_json: &'a str,
    pub check: bool,
    pub force: bool,
}

pub fn execute_update_with_downloader<F>(
    params: ExecuteParams<'_>,
    download: &mut F,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<UpdateOutcome, String>
where
    F: FnMut(&str) -> Result<Vec<u8>, String>,
{
    let ExecuteParams {
        current_version,
        os,
        arch,
        exe,
        release_json,
        check,
        force,
    } = params;
    let plan = plan_update(current_version, os, arch, release_json, check, force)?;
    match plan {
        UpdatePlan::Check {
            current,
            latest,
            target,
            update_available,
            latest_is_older,
        } => Ok(UpdateOutcome {
            current_version: current,
            latest_version: latest,
            target,
            action: if update_available {
                Action::CheckUpdateAvailable
            } else if latest_is_older {
                Action::CheckLatestOlder
            } else {
                Action::CheckUpToDate
            },
        }),
        UpdatePlan::UpToDate { current, latest } => Ok(UpdateOutcome {
            action: Action::UpToDate,
            current_version: current,
            latest_version: latest,
            target: String::new(),
        }),
        UpdatePlan::RefuseDowngrade { current, latest } => Err(refusal_message(&current, &latest)),
        UpdatePlan::Install {
            current,
            latest,
            target,
            forced,
            assets,
        } => {
            let checksum_text = download(&assets.checksum_url).map_err(|e| {
                format!(
                    "failed to download {}: {e}; nothing was changed",
                    assets.checksum_name
                )
            })?;
            let tarball = download(&assets.tarball_url).map_err(|e| {
                format!(
                    "failed to download {}: {e}; nothing was changed",
                    assets.tarball_name
                )
            })?;
            install_downloaded(
                exe,
                &latest,
                &assets.tarball_name,
                &tarball,
                &checksum_text,
                smoke,
            )?;
            Ok(UpdateOutcome {
                current_version: current,
                latest_version: latest,
                target,
                action: if forced {
                    Action::InstalledForced
                } else {
                    Action::Installed
                },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Real CLI shell (async reqwest)
// ---------------------------------------------------------------------------

pub fn smoke_check(path: &Path, expected_version: &str) -> Result<(), String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    // T00 Q6: version probe needs no secrets; allowlist-only env.
    crate::sys::env::apply_allowlisted_env(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("cannot run {} --version: {e}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited with {}",
            path.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains(expected_version) {
        return Err(format!(
            "{} --version printed '{stdout}' which does not contain expected version {expected_version}",
            path.display()
        ));
    }
    Ok(())
}

async fn fetch_bytes(client: &reqwest::Client, url: &str, what: &str) -> Result<Vec<u8>, String> {
    let resp =
        client.get(url).send().await.map_err(|e| {
            format!("failed to download {what} from {url}: {e}; nothing was changed")
        })?;
    if !resp.status().is_success() {
        return Err(format!(
            "downloading {what} from {url} returned HTTP {}; nothing was changed",
            resp.status()
        ));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("failed to read {what} from {url}: {e}; nothing was changed"))
}

/// Real `ember update` entry point. Returns a process exit code.
pub async fn run_update_cli(check: bool, force: bool) -> i32 {
    match run_update(check, force).await {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(e) => {
            eprintln!("update failed: {e}");
            1
        }
    }
}

async fn run_update(check: bool, force: bool) -> Result<String, String> {
    let current_version = env!("CARGO_PKG_VERSION");
    let exe_raw = std::env::current_exe()
        .map_err(|e| format!("cannot locate the running ember executable: {e}"))?;
    let exe = std::fs::canonicalize(&exe_raw).unwrap_or(exe_raw);
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("ember-update/{current_version}"))
        .timeout(Duration::from_secs(120));
    // The Ember repo is private: unauthenticated calls get a bare 404. Accept
    // an optional token from the environment (never logged, never persisted).
    let token = ["EMBER_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    if let Some(token) = token {
        let mut headers = reqwest::header::HeaderMap::new();
        let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|_| {
                "configured GitHub token is not a valid Authorization header value".to_string()
            })?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }
    let client = builder
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))?;
    let resp = client
        .get(RELEASE_LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| {
            format!("failed to query the latest ember release from GitHub ({e}); check your network connection — nothing was changed")
        })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(if status == reqwest::StatusCode::NOT_FOUND {
            format!(
                "GitHub release API returned HTTP 404: no latest release found — if this \
                 repository is private, set EMBER_GITHUB_TOKEN (or GITHUB_TOKEN) with access \
                 to {REPO_SLUG} and retry; nothing was changed"
            )
        } else {
            format!("GitHub release API returned HTTP {status}; nothing was changed")
        });
    }
    let release_json = resp
        .text()
        .await
        .map_err(|e| format!("failed to read GitHub release response: {e}"))?;
    let plan = plan_update(
        current_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &release_json,
        check,
        force,
    )?;
    match plan {
        UpdatePlan::Check {
            current,
            latest,
            target,
            update_available,
            latest_is_older,
        } => Ok(if update_available {
            format!(
                "ember {current} ({}): update available — latest release is {latest}. \
                 Run `ember update` to install it.",
                target
            )
        } else if latest_is_older {
            format!(
                "ember {current}: the latest GitHub release ({latest}) is older than your \
                 installed version; `ember update` would refuse a downgrade without --force."
            )
        } else {
            format!("ember {current}: up to date (latest release is also {latest}); --check downloaded and installed nothing.")
        }),
        UpdatePlan::UpToDate { current, latest } => Ok(format!(
            "ember {current} is up to date (latest release {latest}); nothing to do."
        )),
        UpdatePlan::RefuseDowngrade { current, latest } => Err(refusal_message(&current, &latest)),
        UpdatePlan::Install {
            current,
            latest,
            forced,
            assets,
            ..
        } => {
            let checksum_text =
                fetch_bytes(&client, &assets.checksum_url, &assets.checksum_name).await?;
            let tarball = fetch_bytes(&client, &assets.tarball_url, &assets.tarball_name).await?;
            install_downloaded(
                &exe,
                &latest,
                &assets.tarball_name,
                &tarball,
                &checksum_text,
                &smoke_check,
            )?;
            let bak = sibling_with_suffix(&exe, ".bak");
            Ok(format!(
                "updated ember {current} -> {latest}{}; previous binary kept at {} \
                 (restore manually if needed)",
                if forced { " (--force)" } else { "" },
                bak.display()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Write as _;

    fn v(tag: &str) -> Version {
        parse_version_tag(tag).unwrap()
    }

    fn ok_smoke(_: &Path, _: &str) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn version_compare_equal_newer_older_vprefix() {
        assert_eq!(compare_versions(&v("0.2.0"), &v("0.2.0")), Ordering::Equal);
        assert_eq!(compare_versions(&v("v0.2.0"), &v("0.2.0")), Ordering::Equal);
        assert_eq!(
            compare_versions(&v("0.2.0"), &v("v0.1.9")),
            Ordering::Greater
        );
        assert_eq!(compare_versions(&v("0.1.0"), &v("v0.2.0")), Ordering::Less);
        // Numeric, not lexicographic.
        assert_eq!(
            compare_versions(&v("0.10.0"), &v("0.9.0")),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions(&v("1.0.0"), &v("0.99.99")),
            Ordering::Greater
        );
    }

    #[test]
    fn version_compare_prereleaseish_tags() {
        assert_eq!(
            compare_versions(&v("0.2.0-rc.1"), &v("0.2.0")),
            Ordering::Less
        );
        assert_eq!(
            compare_versions(&v("0.2.0"), &v("0.2.0-rc.1")),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions(&v("v0.2.0-alpha"), &v("0.2.0-alpha.1")),
            Ordering::Less
        );
        assert_eq!(
            compare_versions(&v("0.2.0-rc.2"), &v("0.2.0-rc.10")),
            Ordering::Less
        );
        assert_eq!(
            compare_versions(&v("0.2.0+build.5"), &v("0.2.0")),
            Ordering::Equal
        );
        assert_eq!(
            compare_versions(&v("0.2.0-rc.1+build"), &v("0.2.0-rc.1")),
            Ordering::Equal
        );
    }

    #[test]
    fn version_parse_rejects_garbage() {
        for bad in [
            "",
            "v",
            "0.2",
            "0.2.0.1",
            "x.y.z",
            "0.2.x",
            "0..1",
            "0.2.0-",
            "0.2.0-rc..1",
        ] {
            assert!(
                parse_version_tag(bad).is_err(),
                "expected rejection of {bad:?}"
            );
        }
    }

    #[test]
    fn platform_mapping_and_unsupported() {
        assert_eq!(platform_target("macos", "aarch64").unwrap(), "macos-arm64");
        assert_eq!(platform_target("linux", "x86_64").unwrap(), "linux-x86_64");
        for (os, arch) in [
            ("windows", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "x86_64"),
        ] {
            let e = platform_target(os, arch).unwrap_err();
            assert!(e.contains("unsupported platform"), "{e}");
        }
    }

    fn fixture_release(tag: &str, asset_names: &[&str]) -> String {
        let assets: Vec<serde_json::Value> = asset_names
            .iter()
            .map(|n| {
                serde_json::json!({
                    "name": n,
                    "browser_download_url": format!("https://example.invalid/dl/{n}"),
                })
            })
            .collect();
        serde_json::json!({"tag_name": tag, "draft": false, "assets": assets}).to_string()
    }

    const BOTH_PLATFORMS: [&str; 4] = [
        "ember-0.2.0-linux-x86_64.tar.gz",
        "ember-0.2.0-linux-x86_64.tar.gz.sha256",
        "ember-0.2.0-macos-arm64.tar.gz",
        "ember-0.2.0-macos-arm64.tar.gz.sha256",
    ];

    #[test]
    fn asset_selection_per_platform() {
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let release: Release = serde_json::from_str(&json).unwrap();
        let linux = select_assets(&release, "0.2.0", "linux-x86_64").unwrap();
        assert_eq!(linux.tarball_name, "ember-0.2.0-linux-x86_64.tar.gz");
        assert!(linux.checksum_url.ends_with(".tar.gz.sha256"));
        let mac = select_assets(&release, "0.2.0", "macos-arm64").unwrap();
        assert_eq!(mac.tarball_name, "ember-0.2.0-macos-arm64.tar.gz");
        assert!(mac.tarball_url.contains("macos-arm64"));
    }

    #[test]
    fn asset_selection_missing_tarball_or_sha256_errors() {
        let json = fixture_release("v0.2.0", &["ember-0.2.0-linux-x86_64.tar.gz"]);
        let release: Release = serde_json::from_str(&json).unwrap();
        let e = select_assets(&release, "0.2.0", "linux-x86_64").unwrap_err();
        assert!(e.contains(".sha256"), "{e}");

        let json = fixture_release("v0.2.0", &["ember-0.2.0-linux-x86_64.tar.gz.sha256"]);
        let release: Release = serde_json::from_str(&json).unwrap();
        let e = select_assets(&release, "0.2.0", "linux-x86_64").unwrap_err();
        assert!(e.contains("ember-0.2.0-linux-x86_64.tar.gz'"), "{e}");

        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let release: Release = serde_json::from_str(&json).unwrap();
        let e = select_assets(&release, "0.2.0", "windows-x86_64").unwrap_err();
        assert!(e.contains("windows-x86_64.tar.gz"), "{e}");
    }

    #[test]
    fn checksum_parse_and_verify_pass_fail() {
        // Known vector: sha256("abc").
        let abc_hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_hex(b"abc"), abc_hex);
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let parsed = parse_sha256_file(
            &format!("{abc_hex}  ember-0.2.0-linux-x86_64.tar.gz\n"),
            "ember-0.2.0-linux-x86_64.tar.gz",
        )
        .unwrap();
        assert_eq!(parsed, abc_hex);
        // Uppercase hex normalized; binary-marker '*' tolerated.
        let upper = parse_sha256_file(
            &format!(
                "{} *ember-0.2.0-linux-x86_64.tar.gz\n",
                abc_hex.to_uppercase()
            ),
            "ember-0.2.0-linux-x86_64.tar.gz",
        )
        .unwrap();
        assert_eq!(upper, abc_hex);
        // Wrong filename / short hex / extra lines rejected.
        assert!(parse_sha256_file(
            &format!("{abc_hex}  other.tar.gz\n"),
            "ember-0.2.0-linux-x86_64.tar.gz"
        )
        .is_err());
        assert!(parse_sha256_file(
            "deadbeef  ember-0.2.0-linux-x86_64.tar.gz\n",
            "ember-0.2.0-linux-x86_64.tar.gz"
        )
        .is_err());
        assert!(parse_sha256_file(&format!("{abc_hex}  a\n{abc_hex}  b\n"), "a").is_err());
        assert!(parse_sha256_file("", "a").is_err());
        assert_ne!(sha256_hex(b"abd"), abc_hex);
    }

    #[derive(Clone, Copy, PartialEq)]
    enum TarEntryKind {
        Regular,
        Symlink,
        Dir,
    }

    fn make_tar_gz(entries: &[(&str, TarEntryKind, &[u8])]) -> Vec<u8> {
        // Raw tar writer (the tar Builder refuses to even write `..`/absolute
        // paths, which we need to *test* our guard against).
        fn raw_entry(name: &str, typeflag: u8, linkname: &str, data: &[u8]) -> Vec<u8> {
            let mut block = vec![0u8; 512];
            let put = |block: &mut [u8], range: std::ops::Range<usize>, val: &str| {
                block[range.clone()].copy_from_slice(val.as_bytes());
            };
            put(&mut block, 0..name.len(), name);
            put(&mut block, 100..108, "0000755\0");
            put(&mut block, 108..116, "0000000\0");
            put(&mut block, 116..124, "0000000\0");
            put(&mut block, 124..136, &format!("{:011o} ", data.len()));
            put(&mut block, 136..148, "00000000000 ");
            for b in block[148..156].iter_mut() {
                *b = b' ';
            }
            block[156] = typeflag;
            put(&mut block, 157..157 + linkname.len(), linkname);
            put(&mut block, 257..263, "ustar\0");
            put(&mut block, 263..265, "00");
            let sum: u32 = block.iter().map(|&b| b as u32).sum();
            put(&mut block, 148..156, &format!("{:06o}\0 ", sum));
            let mut out = block;
            out.extend_from_slice(data);
            let pad = (512 - (data.len() % 512)) % 512;
            out.resize(out.len() + pad, 0);
            out
        }
        let mut tar_bytes = Vec::new();
        for (path, kind, data) in entries {
            match kind {
                TarEntryKind::Regular => tar_bytes.extend(raw_entry(path, b'0', "", data)),
                TarEntryKind::Symlink => tar_bytes.extend(raw_entry(path, b'2', "ember", b"")),
                TarEntryKind::Dir => tar_bytes.extend(raw_entry(path, b'5', "", b"")),
            }
        }
        tar_bytes.extend(vec![0u8; 1024]);
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&tar_bytes).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn extraction_accepts_exact_ember_and_skips_readme() {
        let gz = make_tar_gz(&[
            ("ember", TarEntryKind::Regular, b"NEW-BINARY"),
            ("README.md", TarEntryKind::Regular, b"# Ember\n"),
        ]);
        assert_eq!(extract_ember(&gz).unwrap(), b"NEW-BINARY".to_vec());
        // Order flipped still works, and a bare tarball without README works.
        let gz = make_tar_gz(&[
            ("README.md", TarEntryKind::Regular, b"# Ember\n"),
            ("ember", TarEntryKind::Regular, b"NEW-BINARY"),
        ]);
        assert_eq!(extract_ember(&gz).unwrap(), b"NEW-BINARY".to_vec());
        let gz = make_tar_gz(&[("ember", TarEntryKind::Regular, b"ONLY")]);
        assert_eq!(extract_ember(&gz).unwrap(), b"ONLY".to_vec());
    }

    #[test]
    fn extraction_guard_rejects_evil_entries() {
        let cases: Vec<Vec<(&str, TarEntryKind, &[u8])>> = vec![
            vec![
                ("ember", TarEntryKind::Regular, b"X"),
                ("../evil", TarEntryKind::Regular, b"X"),
            ],
            vec![
                ("/abs/path", TarEntryKind::Regular, b"X"),
                ("ember", TarEntryKind::Regular, b"X"),
            ],
            vec![
                ("subdir/ember", TarEntryKind::Regular, b"X"),
                ("ember", TarEntryKind::Regular, b"X"),
            ],
            vec![("ember", TarEntryKind::Symlink, b"")],
            vec![
                ("ember", TarEntryKind::Regular, b"X"),
                ("README.md", TarEntryKind::Symlink, b""),
            ],
            vec![("./ember", TarEntryKind::Regular, b"X")],
            vec![("README.md", TarEntryKind::Regular, b"hi")], // missing ember
            vec![
                ("ember", TarEntryKind::Regular, b"X"),
                ("ember", TarEntryKind::Regular, b"Y"), // duplicate
            ],
            vec![
                ("ember", TarEntryKind::Regular, b"X"),
                ("extra.sh", TarEntryKind::Regular, b"X"),
            ],
            vec![("ember", TarEntryKind::Dir, b"")],
        ];
        for (i, entries) in cases.iter().enumerate() {
            let gz = make_tar_gz(entries);
            assert!(extract_ember(&gz).is_err(), "case {i} must be rejected");
        }
        assert!(extract_ember(b"not a gzip at all").is_err());
    }

    #[test]
    fn decide_table() {
        let cur = v("0.2.0");
        let newer = v("0.3.0");
        let older = v("0.1.0");
        let equal = v("v0.2.0");
        assert_eq!(decide(&cur, &newer, false, false), Decision::InstallNewer);
        assert_eq!(decide(&cur, &newer, true, false), Decision::CheckOnly);
        assert_eq!(decide(&cur, &newer, true, true), Decision::CheckOnly);
        assert_eq!(decide(&cur, &equal, false, false), Decision::UpToDate);
        assert_eq!(decide(&cur, &equal, false, true), Decision::InstallForced);
        assert_eq!(decide(&cur, &equal, true, true), Decision::CheckOnly);
        assert_eq!(
            decide(&cur, &older, false, false),
            Decision::RefuseDowngrade
        );
        assert_eq!(decide(&cur, &older, false, true), Decision::InstallForced);
        assert_eq!(decide(&cur, &older, true, false), Decision::CheckOnly);
    }

    fn write_exe(dir: &Path, bytes: &[u8]) -> PathBuf {
        let exe = dir.join("ember");
        std::fs::write(&exe, bytes).unwrap();
        exe
    }

    fn sha_text_for(tarball_name: &str, tarball: &[u8]) -> Vec<u8> {
        format!("{}  {}\n", sha256_hex(tarball), tarball_name).into_bytes()
    }

    fn good_tarball(new_binary: &[u8]) -> Vec<u8> {
        make_tar_gz(&[
            ("ember", TarEntryKind::Regular, new_binary),
            ("README.md", TarEntryKind::Regular, b"# Ember\n"),
        ])
    }

    /// Downloader serving `tarball_for` per URL suffix; counts calls.
    fn fake_downloader<'a>(
        tarball_name: &'a str,
        tarball: &'a [u8],
        sha_text: &'a [u8],
        calls: &'a Cell<usize>,
        fail: bool,
    ) -> impl FnMut(&str) -> Result<Vec<u8>, String> + 'a {
        move |url: &str| {
            calls.set(calls.get() + 1);
            if fail {
                return Err("offline (fixture)".into());
            }
            if url.ends_with(".sha256") {
                Ok(sha_text.to_vec())
            } else if url.contains(tarball_name.strip_suffix(".tar.gz").unwrap_or(tarball_name)) {
                Ok(tarball.to_vec())
            } else {
                Err(format!("unexpected url {url}"))
            }
        }
    }

    #[test]
    fn install_replaces_atomically_and_preserves_bak() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        install_new_binary(&exe, b"NEW-BINARY", "0.2.0", &ok_smoke).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW-BINARY".to_vec());
        assert_eq!(
            std::fs::read(sibling_with_suffix(&exe, ".bak")).unwrap(),
            b"ORIGINAL".to_vec()
        );
        assert!(!sibling_with_suffix(&exe, ".update.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        // Second install replaces the old .bak.
        install_new_binary(&exe, b"THIRD", "0.3.0", &ok_smoke).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"THIRD".to_vec());
        assert_eq!(
            std::fs::read(sibling_with_suffix(&exe, ".bak")).unwrap(),
            b"NEW-BINARY".to_vec()
        );
    }

    #[test]
    fn install_smoke_failure_pre_install_leaves_exe_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let fail = |_: &Path, _: &str| Err::<(), String>("boom".into());
        let e = install_new_binary(&exe, b"NEW", "0.2.0", &fail).unwrap_err();
        assert!(e.contains("pre-install smoke check"), "{e}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
        assert!(!sibling_with_suffix(&exe, ".update.tmp").exists());
        assert!(!sibling_with_suffix(&exe, ".bak").exists());
    }

    #[test]
    fn install_smoke_failure_post_install_restores_bak() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        // Pass for the staged tmp file, fail for the installed exe path.
        let smoke = |path: &Path, _: &str| -> Result<(), String> {
            if path.file_name().map(|n| n == "ember").unwrap_or(false) {
                Err("post-install boom".into())
            } else {
                Ok(())
            }
        };
        let e = install_new_binary(&exe, b"NEW", "0.2.0", &smoke).unwrap_err();
        assert!(e.contains("restored"), "{e}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
        assert_eq!(
            std::fs::read(sibling_with_suffix(&exe, ".bak")).unwrap(),
            b"ORIGINAL".to_vec()
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_does_not_follow_stale_tmp_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"SENTINEL").unwrap();
        let tmp = sibling_with_suffix(&exe, ".update.tmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        install_new_binary(&exe, b"NEW", "0.2.0", &ok_smoke).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"SENTINEL".to_vec());
        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW".to_vec());
    }

    #[test]
    fn execute_newer_installs_and_check_modifies_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let tarball = good_tarball(b"NEW-BINARY");
        let sha = sha_text_for("ember-0.2.0-linux-x86_64.tar.gz", &tarball);
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);

        // --check: downloader must never be called, exe unchanged.
        let calls = Cell::new(0);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: true,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::CheckUpdateAvailable);
        assert_eq!(out.latest_version, "0.2.0");
        assert_eq!(calls.get(), 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());

        // Real update installs.
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::Installed);
        assert_eq!(std::fs::read(&exe).unwrap(), b"NEW-BINARY".to_vec());
        assert_eq!(
            std::fs::read(sibling_with_suffix(&exe, ".bak")).unwrap(),
            b"ORIGINAL".to_vec()
        );
    }

    #[test]
    fn execute_up_to_date_and_downgrade_refusal_and_force() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let tarball = good_tarball(b"REINSTALLED");
        let sha = sha_text_for("ember-0.2.0-linux-x86_64.tar.gz", &tarball);
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let calls = Cell::new(0);

        // Equal, no force: noop, no downloads.
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.2.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::UpToDate);
        assert_eq!(calls.get(), 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());

        // Equal with --force: reinstalls.
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.2.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: true,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::InstalledForced);
        assert_eq!(std::fs::read(&exe).unwrap(), b"REINSTALLED".to_vec());

        // Older latest without --force: refused, no downloads, exe unchanged.
        std::fs::write(&exe, b"ORIGINAL").unwrap();
        let before = calls.get();
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.3.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains("refusing to downgrade"), "{e}");
        assert_eq!(calls.get(), before);
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());

        // Older latest with --force: downgrade installs; --check of older reports.
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.3.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: true,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::CheckLatestOlder);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let out = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.3.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: true,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap();
        assert_eq!(out.action, Action::InstalledForced);
        assert_eq!(std::fs::read(&exe).unwrap(), b"REINSTALLED".to_vec());
    }

    #[test]
    fn execute_checksum_mismatch_and_network_error_leave_exe_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let tarball = good_tarball(b"NEW");
        let bad_sha = format!("{}  ember-0.2.0-linux-x86_64.tar.gz\n", "0".repeat(64)).into_bytes();
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let calls = Cell::new(0);

        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &bad_sha,
            &calls,
            false,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains("checksum mismatch"), "{e}");
        assert_eq!(
            sha256_hex(&std::fs::read(&exe).unwrap()),
            sha256_hex(b"ORIGINAL")
        );
        assert!(!sibling_with_suffix(&exe, ".bak").exists());
        assert!(!sibling_with_suffix(&exe, ".update.tmp").exists());

        // Network-error fixture: hash before == after.
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &bad_sha,
            &calls,
            true,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains("offline"), "{e}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
    }

    #[test]
    fn execute_missing_asset_and_unsupported_platform_error_before_download() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let calls = Cell::new(0);
        let tarball = good_tarball(b"NEW");
        let sha = sha_text_for("ember-0.2.0-linux-x86_64.tar.gz", &tarball);

        let json = fixture_release("v0.2.0", &["ember-0.2.0-linux-x86_64.tar.gz"]);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains(".sha256"), "{e}");
        assert_eq!(calls.get(), 0);

        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "windows",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains("unsupported platform"), "{e}");
        assert_eq!(calls.get(), 0);
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
    }

    #[test]
    fn execute_evil_tarball_rejected_exe_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let evil = make_tar_gz(&[
            ("ember", TarEntryKind::Regular, b"NEW"),
            ("../evil", TarEntryKind::Regular, b"X"),
        ]);
        let sha = sha_text_for("ember-0.2.0-linux-x86_64.tar.gz", &evil);
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let calls = Cell::new(0);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &evil,
            &sha,
            &calls,
            false,
        );
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &ok_smoke,
        )
        .unwrap_err();
        assert!(e.contains("refusing to extract"), "{e}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
        assert!(!dir.path().join("evil").exists());
    }

    #[test]
    fn execute_smoke_failure_restores_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let exe = write_exe(dir.path(), b"ORIGINAL");
        let tarball = good_tarball(b"NEW");
        let sha = sha_text_for("ember-0.2.0-linux-x86_64.tar.gz", &tarball);
        let json = fixture_release("v0.2.0", &BOTH_PLATFORMS);
        let calls = Cell::new(0);
        let mut dl = fake_downloader(
            "ember-0.2.0-linux-x86_64.tar.gz",
            &tarball,
            &sha,
            &calls,
            false,
        );
        let smoke = |path: &Path, _: &str| -> Result<(), String> {
            if path.file_name().map(|n| n == "ember").unwrap_or(false) {
                Err("post-install boom".into())
            } else {
                Ok(())
            }
        };
        let e = execute_update_with_downloader(
            ExecuteParams {
                current_version: "0.1.0",
                os: "linux",
                arch: "x86_64",
                exe: &exe,
                release_json: &json,
                check: false,
                force: false,
            },
            &mut dl,
            &smoke,
        )
        .unwrap_err();
        assert!(e.contains("restored"), "{e}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"ORIGINAL".to_vec());
    }
}
