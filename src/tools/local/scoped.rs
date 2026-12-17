//! Restricted workflow files. Open every component separately without
//! following symlinks, starting from the workspace's pinned capability.
use super::{read, truncate, Workspace};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use serde_json::Value;
use std::io::{self, Read, Seek, Write};

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn valid(path: &str) -> bool {
    path.len() <= 4096
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\\', ':', '*', '?', '[', ']', '\0'])
        })
}

pub(crate) fn supported(grant: &str, walk: bool) -> bool {
    matches!(grant, "**" | "**/*")
        || grant
            .strip_suffix("/**")
            .map_or_else(|| !walk && valid(grant), valid)
}

pub(crate) fn matches(grant: &str, path: &str, walk: bool) -> bool {
    if !supported(grant, walk) || !(valid(path) || (walk && path == ".")) {
        return false;
    }
    if matches!(grant, "**" | "**/*") {
        return true;
    }
    if let Some(prefix) = grant.strip_suffix("/**") {
        return (walk && path == prefix)
            || path
                .strip_prefix(prefix)
                .is_some_and(|s| s.starts_with('/'));
    }
    path == grant
}

fn descend(mut dir: Dir, path: &str, create: bool) -> io::Result<Dir> {
    if path == "." {
        return Ok(dir);
    }
    if !valid(path) {
        return Err(denied());
    }
    for component in path.split('/') {
        dir = match dir.open_dir_nofollow(component) {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                dir.create_dir(component)?;
                dir.open_dir_nofollow(component)?
            }
            other => other?,
        };
    }
    Ok(dir)
}

fn open(dir: &Dir, name: &str, tool: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(tool != "write")
        .write(matches!(tool, "edit" | "write"))
        .create(tool == "write")
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(denied());
    }
    Ok(file)
}

fn file_action(root: Dir, tool: &str, path: &str, args: &Value) -> io::Result<String> {
    if !valid(path) {
        return Err(denied());
    }
    let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
    let new = match tool {
        "write" => Some(args["content"].as_str().ok_or_else(denied)?),
        "edit" => Some(args["new_string"].as_str().ok_or_else(denied)?),
        "read" => None,
        _ => return Err(denied()),
    };
    let dir = descend(root, parent, tool == "write")?;
    let mut file = open(&dir, name, tool)?;
    let Some(new) = new else {
        let lines = args["max_lines"].as_u64().unwrap_or(2000) as usize;
        return read::read_preview(file, lines);
    };
    let output = if tool == "edit" {
        let old = args["old_string"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(denied)?;
        let mut text = String::new();
        (&mut file).take(1_000_001).read_to_string(&mut text)?;
        if text.len() > 1_000_000 || text.matches(old).take(2).count() != 1 {
            return Err(denied());
        }
        file.rewind()?;
        text.replacen(old, new, 1)
    } else {
        new.to_owned()
    };
    file.set_len(0)?;
    file.write_all(output.as_bytes())?;
    Ok(format!("Wrote {} bytes to {path}", output.len()))
}

fn walk(root: Dir, path: &str, query: Option<&str>, depth: u64) -> io::Result<String> {
    let mut stack = vec![(descend(root, path, false)?, path.to_owned(), 0)];
    let mut out = Vec::new();
    let mut visited = 0;
    while let Some((dir, prefix, level)) = stack.pop() {
        for entry in dir.entries()?.flatten() {
            visited += 1;
            if visited > 5000 || out.len() >= 200 {
                return Ok(out.join("\n"));
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !valid(&name) {
                continue;
            }
            let label = format!("{prefix}/{name}");
            if label.len() > 4096 {
                continue;
            }
            if let Ok(child) = dir.open_dir_nofollow(&name) {
                if query.is_none() {
                    out.push(format!("{label}/"));
                }
                if level < depth
                    && !matches!(name.as_str(), ".git" | "target" | "node_modules")
                    && stack.len() < 64
                {
                    stack.push((child, label, level + 1));
                }
            } else if let Some(q) = query {
                let Ok(Some(text)) = open(&dir, &name, "read").and_then(read::read_search_text)
                else {
                    continue;
                };
                for (i, line) in text.lines().enumerate().filter(|(_, l)| l.contains(q)) {
                    out.push(format!("{label}:{}: {}", i + 1, truncate(line.trim(), 300)));
                    if out.len() >= 200 {
                        break;
                    }
                }
            } else {
                out.push(label);
            }
        }
    }
    Ok(out.join("\n"))
}

pub(crate) fn execute(ws: &Workspace, tool: &str, path: &str, args: &Value) -> io::Result<String> {
    let root = ws.root_dir().map_err(|_| denied())?;
    match tool {
        "list" => walk(root, path, None, args["max_depth"].as_u64().unwrap_or(3)),
        "search" => walk(
            root,
            path,
            Some(args["query"].as_str().ok_or_else(denied)?),
            64,
        ),
        _ => file_action(root, tool, path, args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn paths_require_component_boundaries() {
        assert!(matches("docs/**", "docs/plan.md", false));
        assert!(matches("docs/**", "docs", true));
        assert!(matches("docs/a", "docs/a", false));
        assert!(!matches("docs/a", "docs/a", true));
        for bad in [
            "docs2/a",
            "docs/../secret",
            "docs//a",
            "docs/./a",
            "/docs/a",
            "docs\\secret",
        ] {
            assert!(!matches("docs/**", bad, false));
        }
    }
    #[test]
    fn confined_files_and_walk() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let ws = Workspace::new(temp.path().into());
        execute(&ws, "write", "docs/a", &json!({"content":"hello"}))?;
        execute(
            &ws,
            "edit",
            "docs/a",
            &json!({"old_string":"hello","new_string":"world"}),
        )?;
        assert!(execute(&ws, "read", "docs/a", &Value::Null)?.contains("world"));
        assert!(execute(&ws, "search", "docs", &json!({"query":"world"}))?.contains("docs/a"));
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn aliases_cannot_redirect_open_or_truncate() -> io::Result<()> {
        use std::{fs, os::unix::fs::symlink};
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let ws = Workspace::new(root.into());
        fs::create_dir(root.join("allowed"))?;
        fs::write(root.join("secret"), "private")?;
        symlink("../secret", root.join("allowed/alias"))?;
        symlink("..", root.join("allowed/dir"))?;
        fs::hard_link(root.join("secret"), root.join("allowed/hard"))?;
        for path in ["allowed/alias", "allowed/dir/secret", "allowed/hard"] {
            assert!(execute(&ws, "read", path, &Value::Null).is_err());
            assert!(execute(&ws, "write", path, &json!({"content":"bad"})).is_err());
        }
        assert!(execute(&ws, "search", "allowed", &json!({"query":"private"}))?.is_empty());
        assert_eq!(fs::read_to_string(root.join("secret"))?, "private");
        Ok(())
    }
}
