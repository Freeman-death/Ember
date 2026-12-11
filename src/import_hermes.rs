//! Explicit one-time import from a Hermes home (T17 D2).
//!
//! This is the ONLY runtime module that reads `~/.hermes`. Ember's
//! normal configuration and skill discovery never touch that home;
//! `ember import hermes` copies skills and (optionally) the OpenRouter
//! key into Ember-native locations (`~/.config/ember/`), after which
//! the Hermes home may change or disappear without affecting Ember.
//! The API key is never included in any report, log, or return value
//! surfaced to callers beyond the destination `.env` file itself.

use std::io;
use std::path::{Path, PathBuf};

use crate::config::parse_env_file;
use crate::skills::discover_skills;

pub fn hermes_home(home: &Path) -> PathBuf {
    home.join(".hermes")
}

pub fn hermes_skills_dir(home: &Path) -> PathBuf {
    hermes_home(home).join("skills")
}

/// Hermes `.env` candidates in the pre-T17 precedence order: the
/// software-builder profile first, then the top-level Hermes `.env`.
pub fn hermes_env_candidates(home: &Path) -> Vec<PathBuf> {
    let root = hermes_home(home);
    vec![
        root.join("profiles").join("software-builder").join(".env"),
        root.join(".env"),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillsImportReport {
    /// Skill names copied in this run.
    pub imported: Vec<String>,
    /// Skill names skipped because a destination file already existed.
    pub skipped_existing: Vec<String>,
    /// Manifest recording source body hashes for this import.
    pub manifest_path: PathBuf,
}

fn upsert_manifest(dest_root: &Path, entries: &[(String, String, String)]) -> io::Result<PathBuf> {
    let manifest_path = dest_root.join("hermes-import.json");
    let mut existing: Vec<serde_json::Value> = match std::fs::read_to_string(&manifest_path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    for (name, source_dir, source_hash) in entries {
        let entry = serde_json::json!({
            "name": name,
            "source_dir": source_dir,
            "source_hash": source_hash,
        });
        if let Some(slot) = existing
            .iter_mut()
            .find(|e| e.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))
        {
            *slot = entry;
        } else {
            existing.push(entry);
        }
    }
    let text = serde_json::to_string_pretty(&existing)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    std::fs::write(&manifest_path, format!("{text}\n"))?;
    Ok(manifest_path)
}

/// Copy discovered skills (only each skill's `SKILL.md`) from
/// `src_root` into `dest_root/<skill-dir>/SKILL.md`, recording each
/// source body hash in `hermes-import.json` under `dest_root`.
/// Existing destination files are never overwritten. Non-skill files
/// and any other keys in skill frontmatter are not copied specially:
/// only the validated `SKILL.md` file itself is copied.
pub fn import_skills_from(src_root: &Path, dest_root: &Path) -> io::Result<SkillsImportReport> {
    let discovered = discover_skills(&[src_root.to_path_buf()]);
    std::fs::create_dir_all(dest_root)?;
    let mut report = SkillsImportReport {
        manifest_path: dest_root.join("hermes-import.json"),
        ..Default::default()
    };
    let mut manifest_entries: Vec<(String, String, String)> = Vec::new();
    for skill in &discovered {
        let Some(dir_name) = skill
            .path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
        else {
            continue;
        };
        let dest_file = dest_root.join(&dir_name).join("SKILL.md");
        if dest_file.exists() {
            report.skipped_existing.push(skill.name.clone());
            continue;
        }
        if let Some(parent) = dest_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&skill.path, &dest_file)?;
        report.imported.push(skill.name.clone());
        manifest_entries.push((skill.name.clone(), dir_name, skill.body_hash.clone()));
    }
    if !manifest_entries.is_empty() {
        report.manifest_path = upsert_manifest(dest_root, &manifest_entries)?;
    }
    Ok(report)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvImportOutcome {
    Imported,
    AlreadyPresent,
    NotFound,
}

fn write_env_file_0600(dest: &Path, key: &str) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = format!("OPENROUTER_API_KEY={key}\n");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(dest)?;
        file.write_all(content.as_bytes())?;
        // A pre-existing file keeps its old mode on open; tighten it.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(dest, content)?;
    }
    Ok(())
}

/// Copy the OpenRouter key from the first Hermes `.env` candidate that
/// has one into `dest` (mode `0600` on Unix). Never overwrites a
/// destination that already holds a key. The key value appears only
/// in `dest`, never in the returned outcome.
pub fn import_env_key_from(candidates: &[PathBuf], dest: &Path) -> io::Result<EnvImportOutcome> {
    if parse_env_file(dest)
        .get("OPENROUTER_API_KEY")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return Ok(EnvImportOutcome::AlreadyPresent);
    }
    for candidate in candidates {
        let map = parse_env_file(candidate);
        if let Some(key) = map
            .get("OPENROUTER_API_KEY")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            write_env_file_0600(dest, key)?;
            return Ok(EnvImportOutcome::Imported);
        }
    }
    Ok(EnvImportOutcome::NotFound)
}

/// True when either pre-T17 Hermes `.env` holds an OpenRouter key.
/// The value itself is never returned.
pub fn hermes_key_present(home: &Path) -> bool {
    hermes_env_candidates(home).iter().any(|path| {
        parse_env_file(path)
            .get("OPENROUTER_API_KEY")
            .is_some_and(|v| !v.trim().is_empty())
    })
}

/// True when the Hermes skills dir holds at least one discoverable skill.
pub fn hermes_skills_present(home: &Path) -> bool {
    !discover_skills(&[hermes_skills_dir(home)]).is_empty()
}

/// Deprecation hints for `ember --doctor` (T17 plan step 1): warn only
/// when a Hermes file would previously have been used — i.e. no
/// Ember-native key/skills were found but Hermes ones exist — with the
/// exact remedy. Never includes any secret value.
pub fn deprecation_hints(
    home: &Path,
    ember_key_present: bool,
    ember_skills_present: bool,
) -> Vec<String> {
    let mut hints = Vec::new();
    if !ember_key_present && hermes_key_present(home) {
        hints.push(
            "warning: an OpenRouter key exists only under ~/.hermes/*.env; Ember no longer reads it. \
             Run `ember import hermes --env` to copy it to ~/.config/ember/.env, \
             or set OPENROUTER_API_KEY / EMBER_ENV_FILE."
                .to_string(),
        );
    }
    if !ember_skills_present && hermes_skills_present(home) {
        hints.push(
            "warning: skills exist only under ~/.hermes/skills; Ember no longer reads that dir. \
             Run `ember import hermes --skills` to copy them to ~/.config/ember/skills, \
             or set EMBER_USER_SKILLS_DIR."
                .to_string(),
        );
    }
    hints
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportHermesReport {
    pub skills: Option<SkillsImportReport>,
    pub env: Option<EnvImportOutcome>,
}

/// Import from the Hermes home under `home` into Ember-native paths.
pub fn import_hermes(
    home: &Path,
    ember_skills_dir: &Path,
    ember_env_dest: &Path,
    skills: bool,
    env: bool,
) -> io::Result<ImportHermesReport> {
    let skills_report = if skills {
        Some(import_skills_from(
            &hermes_skills_dir(home),
            ember_skills_dir,
        )?)
    } else {
        None
    };
    let env_outcome = if env {
        Some(import_env_key_from(
            &hermes_env_candidates(home),
            ember_env_dest,
        )?)
    } else {
        None
    };
    Ok(ImportHermesReport {
        skills: skills_report,
        env: env_outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{body_hash, discover_skills, verified_skill_body};
    use std::os::unix::fs::PermissionsExt;

    fn write_skill(root: &Path, dir: &str, name: &str, body: &str) {
        let d = root.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test skill\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn import_skills_copies_only_skill_files_and_survives_source_removal() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let src = hermes_skills_dir(&home);
        write_skill(&src, "alpha", "alpha", "body of alpha");
        write_skill(&src, "beta", "beta", "body of beta");
        // Non-skill / secret-looking files must not be copied.
        std::fs::write(src.join("alpha").join("secret.txt"), "do-not-copy").unwrap();
        std::fs::write(src.join("README.md"), "not a skill").unwrap();
        // Invalid skill (no frontmatter) is skipped by discovery.
        let bad = src.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("SKILL.md"), "no frontmatter").unwrap();

        let dest = td.path().join(".config/ember/skills");
        let report = import_skills_from(&src, &dest).unwrap();
        assert_eq!(report.imported, ["alpha", "beta"]);
        assert!(report.skipped_existing.is_empty());
        assert!(dest.join("alpha/SKILL.md").is_file());
        assert!(!dest.join("alpha/secret.txt").exists());
        assert!(!dest.join("README.md").exists());
        assert!(!dest.join("bad/SKILL.md").exists());
        // Source hash recorded in the manifest.
        let manifest = std::fs::read_to_string(&report.manifest_path).unwrap();
        assert!(
            manifest.contains(&body_hash("body of alpha\n")),
            "{manifest}"
        );
        assert!(manifest.contains("\"alpha\""), "{manifest}");

        // Delete the fake Hermes tree entirely: Ember skills still load.
        std::fs::remove_dir_all(hermes_home(&home)).unwrap();
        let found = discover_skills(std::slice::from_ref(&dest));
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        let (name, body) = verified_skill_body(&found[0].path, &found[0].body_hash).unwrap();
        assert_eq!(name, "alpha");
        assert!(body.contains("body of alpha"));

        // Re-import never overwrites existing destination skills.
        write_skill(&src, "alpha", "alpha", "body of alpha");
        let report2 = import_skills_from(&src, &dest).unwrap();
        assert!(report2.imported.is_empty());
        assert_eq!(report2.skipped_existing, ["alpha"]);
    }

    #[test]
    fn import_env_key_writes_0600_and_never_exposes_key_in_report() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let profile_env = hermes_env_candidates(&home)[0].clone();
        std::fs::create_dir_all(profile_env.parent().unwrap()).unwrap();
        std::fs::write(&profile_env, "OPENROUTER_API_KEY=sentinel-import-key\n").unwrap();
        write_env_file_dest_helper(&home);
        let dest = td.path().join(".config/ember/.env");
        let report = import_hermes(&home, &td.path().join("skills"), &dest, false, true).unwrap();
        assert_eq!(report.env, Some(EnvImportOutcome::Imported));
        assert!(
            !format!("{report:?}").contains("sentinel-import-key"),
            "key leaked into report: {report:?}"
        );
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "OPENROUTER_API_KEY=sentinel-import-key\n"
        );
        // Second run: existing key is kept, not overwritten.
        std::fs::write(&profile_env, "OPENROUTER_API_KEY=changed-key\n").unwrap();
        let report2 = import_env_key_from(&hermes_env_candidates(&home), &dest).unwrap();
        assert_eq!(report2, EnvImportOutcome::AlreadyPresent);
        assert!(!std::fs::read_to_string(&dest)
            .unwrap()
            .contains("changed-key"));
    }

    fn write_env_file_dest_helper(home: &Path) {
        // Top-level Hermes env also exists; profile precedence must win.
        std::fs::create_dir_all(hermes_home(home)).unwrap();
        std::fs::write(
            hermes_home(home).join(".env"),
            "OPENROUTER_API_KEY=top-level-key\n",
        )
        .unwrap();
    }

    #[test]
    fn import_env_key_not_found_when_no_hermes_env() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let dest = td.path().join(".config/ember/.env");
        let outcome = import_env_key_from(&hermes_env_candidates(&home), &dest).unwrap();
        assert_eq!(outcome, EnvImportOutcome::NotFound);
        assert!(!dest.exists());
    }

    #[test]
    fn deprecation_hints_warn_only_when_hermes_would_have_been_used() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        // Nothing anywhere: no hints.
        assert!(deprecation_hints(&home, false, false).is_empty());

        let profile_env = hermes_env_candidates(&home)[0].clone();
        std::fs::create_dir_all(profile_env.parent().unwrap()).unwrap();
        std::fs::write(&profile_env, "OPENROUTER_API_KEY=hint-sentinel\n").unwrap();
        write_skill(&hermes_skills_dir(&home), "alpha", "alpha", "body");

        let hints = deprecation_hints(&home, false, false);
        assert_eq!(hints.len(), 2);
        assert!(hints[0].contains("ember import hermes --env"), "{hints:?}");
        assert!(hints[0].contains("OPENROUTER_API_KEY"), "{hints:?}");
        assert!(
            hints[1].contains("ember import hermes --skills"),
            "{hints:?}"
        );
        assert!(hints[1].contains("EMBER_USER_SKILLS_DIR"), "{hints:?}");
        for hint in &hints {
            assert!(!hint.contains("hint-sentinel"), "key leaked: {hint}");
        }
        // Ember-native key/skills present: no warnings.
        assert!(deprecation_hints(&home, true, true).is_empty());
        // Each side independently.
        assert_eq!(deprecation_hints(&home, true, false).len(), 1);
        assert_eq!(deprecation_hints(&home, false, true).len(), 1);
    }
}
