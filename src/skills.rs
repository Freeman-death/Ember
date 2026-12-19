//! On-demand skill discovery (P1 slice 6).
//!
//! Scans `<workspace>/.ember/skills/*/SKILL.md` and the user skills dir
//! (`~/.config/ember/skills` by default, override `EMBER_USER_SKILLS_DIR`),
//! reading ONLY the frontmatter `name`/`description` plus a hash of the
//! body. Skill bodies are never stored in the database; the body is
//! re-read from its path at activation-resolve time and only injected
//! when its hash still matches the registry. Copying skills in from
//! another tool's home is the explicit `ember import hermes` command
//! (T17 D2, see `import_hermes`) — runtime discovery never reads that home.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub body_hash: String,
}

/// Roots in priority order: workspace skills shadow same-named user skills.
pub fn skill_roots(workspace: &Path, user_skills_dir: &Path) -> Vec<PathBuf> {
    vec![
        workspace.join(".ember").join("skills"),
        user_skills_dir.to_path_buf(),
    ]
}

/// FNV-1a 64-bit hex. A staleness check (has the body changed since
/// discovery?), not a cryptographic integrity claim.
pub fn body_hash(body: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in body.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn strip_quotes(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Parse `---` frontmatter: returns (name, description, body) when a
/// non-empty top-level `name:` is present. Only `name`/`description`
/// are read; every other key is ignored (never copied anywhere).
pub fn split_skill_frontmatter(text: &str) -> Option<(String, String, String)> {
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut body: Option<String> = None;
    let mut offset = 0usize;
    let mut first = true;
    for line in text.lines() {
        offset += line.len() + 1; // + newline (approx. for \n files)
        if first {
            first = false;
            if line.trim() != "---" {
                return None;
            }
            continue;
        }
        if line.trim() == "---" {
            body = Some(text[offset.min(text.len())..].to_string());
            break;
        }
        let trimmed = line.trim();
        if let Some(v) = trimmed.strip_prefix("name:") {
            name = Some(strip_quotes(v));
        } else if let Some(v) = trimmed.strip_prefix("description:") {
            description = strip_quotes(v);
        }
    }
    let name = name.filter(|n| !n.is_empty())?;
    Some((name, description, body?))
}

/// Discover skills under each root: exactly one level
/// (`<root>/<dir>/SKILL.md`). Missing/unreadable entries are skipped.
/// First root wins on duplicate names.
pub fn discover_skills(roots: &[PathBuf]) -> Vec<DiscoveredSkill> {
    let mut out: Vec<DiscoveredSkill> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for root in roots {
        let Ok(read_dir) = std::fs::read_dir(root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = read_dir
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            let path = dir.join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Some((name, description, body)) = split_skill_frontmatter(&text) else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            out.push(DiscoveredSkill {
                name,
                path,
                description,
                body_hash: body_hash(&body),
            });
        }
    }
    out
}

/// Re-read and re-parse a skill file at resolve time; returns
/// (name, body) only when the body hash still matches the registry.
pub fn verified_skill_body(path: &Path, expected_hash: &str) -> Option<(String, String)> {
    let text = std::fs::read_to_string(path).ok()?;
    let (name, _desc, body) = split_skill_frontmatter(&text)?;
    if body_hash(&body) != expected_hash {
        return None;
    }
    Some((name, body))
}

#[derive(Debug)]
pub(crate) struct SkillBodyTooLarge;

/// Snapshot-only variant that bounds bytes read even if the file grows
/// between metadata checks. Unreadable or stale skills remain omitted.
pub(crate) fn verified_skill_body_bounded(
    path: &Path,
    expected_hash: &str,
    max_bytes: usize,
) -> Result<(Option<(String, String)>, usize), SkillBodyTooLarge> {
    use std::io::Read;

    let Ok(file) = std::fs::File::open(path) else {
        return Ok((None, 0));
    };
    let mut bytes = Vec::new();
    if file
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok((None, 0));
    }
    if bytes.len() > max_bytes {
        return Err(SkillBodyTooLarge);
    }
    let bytes_read = bytes.len();
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok((None, bytes_read));
    };
    let Some((name, _description, body)) = split_skill_frontmatter(&text) else {
        return Ok((None, bytes_read));
    };
    if body_hash(&body) != expected_hash {
        return Ok((None, bytes_read));
    }
    Ok((Some((name, body)), bytes_read))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_parses_name_description_body() {
        let text = "---\nname: alpha\ndescription: \"Alpha skill\"\nsecret_key: nope\n---\nBODY MARKER\nline2\n";
        let (name, desc, body) = split_skill_frontmatter(text).expect("parse");
        assert_eq!(name, "alpha");
        assert_eq!(desc, "Alpha skill");
        assert!(body.contains("BODY MARKER"), "{body:?}");
        assert!(!body.contains("secret_key"));
    }

    #[test]
    fn frontmatter_requires_name_and_closing_fence() {
        assert!(split_skill_frontmatter("---\ndescription: x\n---\nbody").is_none());
        assert!(split_skill_frontmatter("---\nname: x\nbody").is_none());
        assert!(split_skill_frontmatter("name: x\n---\nbody").is_none());
        assert!(split_skill_frontmatter("---\nname:\n---\nbody").is_none());
    }

    #[test]
    fn bounded_verified_skill_read_refuses_oversized_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("SKILL.md");
        std::fs::write(
            &path,
            format!("---\nname: alpha\n---\n{}", "x".repeat(4096)),
        )
        .expect("write skill");

        assert!(verified_skill_body_bounded(&path, "unused", 128).is_err());
    }

    #[test]
    fn discovery_workspace_shadows_user_and_skips_invalid() {
        let dir = tempfile::tempdir().expect("td");
        let ws_root = dir.path().join("ws-skills");
        let user_root = dir.path().join("user-skills");
        for (root, name, desc) in [
            (&ws_root, "alpha", "workspace alpha"),
            (&user_root, "alpha", "user alpha shadowed"),
            (&user_root, "beta", "user beta"),
        ] {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {desc}\n---\nbody of {name}\n"),
            )
            .unwrap();
        }
        let bad = user_root.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("SKILL.md"), "no frontmatter here").unwrap();

        let found = discover_skills(&[ws_root, user_root]);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert_eq!(found[0].description, "workspace alpha");
        // Bodies are never carried in the discovered record beyond a hash.
        assert_eq!(found[0].body_hash.len(), 16);
        let (name, body) =
            verified_skill_body(&found[0].path, &found[0].body_hash).expect("verified");
        assert_eq!(name, "alpha");
        assert!(body.contains("body of alpha"));
        assert!(verified_skill_body(&found[0].path, "deadbeefdeadbeef").is_none());
    }
}
