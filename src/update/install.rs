use std::path::{Path, PathBuf};

use super::checksum::{parse_sha256_file, sha256_hex};
use super::extract::extract_ember;
use super::REPO_SLUG;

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

fn remove_file_best_effort(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Stat the current executable and return its parent directory,
/// refusing symlinks and non-regular files.
fn validate_exe_target(exe: &Path) -> Result<PathBuf, String> {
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
    exe.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .ok_or_else(|| format!("executable {} has no parent directory", exe.display()))
}

fn permission_hint(parent: &Path) -> String {
    format!(
        "cannot write {}: the directory must be writable by this user (ember does not use sudo — \
         fix permissions or reinstall manually from https://github.com/{REPO_SLUG}/releases)",
        parent.display()
    )
}

/// Write the new binary beside the exe, then fsync before any rename.
fn write_staged_binary(tmp: &Path, new_bytes: &[u8], perm_hint: &str) -> Result<(), String> {
    prepare_fresh_file(tmp)?;
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp)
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
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| {
            format!(
                "failed to chmod {}: {e}; nothing was changed",
                tmp.display()
            )
        })?;
    }
    Ok(())
}

/// Smoke-check the staged binary before touching the installed one.
fn pre_install_smoke_check(
    tmp: &Path,
    expected_version: &str,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    if let Err(e) = smoke(tmp, expected_version) {
        remove_file_best_effort(tmp);
        return Err(format!(
            "downloaded ember {expected_version} failed its pre-install smoke check ({e}); \
             current binary is unchanged"
        ));
    }
    Ok(())
}

/// Back up the current binary (replacing any old .bak) before the rename.
fn backup_current_binary(exe: &Path, bak: &Path, bak_tmp: &Path) -> Result<(), String> {
    prepare_fresh_file(bak_tmp)?;
    std::fs::copy(exe, bak_tmp).map_err(|e| format!("failed to back up current binary: {e}"))?;
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(bak_tmp) {
        f.sync_all()
            .map_err(|e| format!("failed to sync backup: {e}"))?;
    }
    std::fs::rename(bak_tmp, bak)
        .map_err(|e| format!("failed to save backup {}: {e}", bak.display()))
}

/// Restore the previous binary from `.bak` over `exe` (via a staged copy).
fn restore_backup(exe: &Path, bak: &Path) -> Result<(), String> {
    let restore_tmp = sibling_with_suffix(exe, ".update.tmp");
    prepare_fresh_file(&restore_tmp)
        .and_then(|()| {
            std::fs::copy(bak, &restore_tmp)
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .and_then(|()| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&restore_tmp, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::rename(&restore_tmp, exe).map_err(|e| e.to_string())
        })
}

/// Post-install smoke check; restore the backup on failure.
fn post_install_smoke_check(
    exe: &Path,
    bak: &Path,
    parent: &Path,
    expected_version: &str,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    if let Err(e) = smoke(exe, expected_version) {
        if restore_backup(exe, bak).is_err() {
            let restore_tmp = sibling_with_suffix(exe, ".update.tmp");
            remove_file_best_effort(&restore_tmp);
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
    let parent = validate_exe_target(exe)?;
    let tmp = sibling_with_suffix(exe, ".update.tmp");
    let bak = sibling_with_suffix(exe, ".bak");
    let bak_tmp = sibling_with_suffix(exe, ".bak.tmp");
    let perm_hint = permission_hint(&parent);

    // Write the new binary beside the exe, then fsync before any rename.
    write_staged_binary(&tmp, new_bytes, &perm_hint)?;

    // Smoke-check the staged binary before touching the installed one.
    pre_install_smoke_check(&tmp, expected_version, smoke)?;

    // Back up the current binary (replacing any old .bak) before the rename.
    if let Err(e) = backup_current_binary(exe, &bak, &bak_tmp) {
        let _ = std::fs::remove_file(&bak_tmp);
        remove_file_best_effort(&tmp);
        return Err(format!("{e}; current binary is unchanged"));
    }

    // Atomic replace.
    if let Err(e) = std::fs::rename(&tmp, exe) {
        remove_file_best_effort(&tmp);
        return Err(format!(
            "failed to install {} over {}: {e}; current binary is unchanged (backup at {})",
            tmp.display(),
            exe.display(),
            bak.display()
        ));
    }
    fsync_dir_best_effort(&parent);

    // Post-install smoke check; restore the backup on failure.
    post_install_smoke_check(exe, &bak, &parent, expected_version, smoke)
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
