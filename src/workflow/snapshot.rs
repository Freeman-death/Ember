//! Stage outside SQLite. Publish the pinned artifact only alongside settlement.
use super::def::SnapshotKind;
use super::graph::{self, Attempt, GraphError, Revision, SnapshotMetadata};
use super::manifest::{copy_manifest, revision_hash};
use crate::store::Db;
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, DirBuilder};
use rusqlite::Connection;
use std::io;
use std::io::Read;
use std::path::{Component, Path};

struct Staging {
    store: Dir,
    name: String,
    published: bool,
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.store.remove_dir_all(&self.name);
        }
    }
}

pub(crate) struct Prepared {
    staging: Staging,
    metadata: SnapshotMetadata,
}

impl Prepared {
    pub(crate) fn publish(
        &self,
        conn: &Connection,
        key: Attempt<'_>,
        expected_generation: i64,
    ) -> Result<Revision, GraphError> {
        graph::install(conn, key, expected_generation, &self.metadata, true)
    }

    pub(crate) fn keep(mut self) {
        self.staging.published = true;
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

fn source_dir(root: &Dir, source: &Path, data: &Dir) -> io::Result<Dir> {
    if source.as_os_str().is_empty() || source.to_string_lossy().contains('\\') {
        return Err(invalid());
    }
    let data = data.dir_metadata()?;
    let reject_data = |dir: &Dir| {
        let current = dir.dir_metadata()?;
        if current.dev() == data.dev() && current.ino() == data.ino() {
            return Err(invalid());
        }
        Ok(())
    };
    let mut dir = root.try_clone()?;
    reject_data(&dir)?;
    for component in source.components() {
        match component {
            Component::Normal(name) => dir = dir.open_dir_nofollow(name)?,
            Component::CurDir => (),
            _ => return Err(invalid()),
        }
        reject_data(&dir)?;
    }
    Ok(dir)
}

// Resolve only the metadata needed to identify HEAD. Git itself would
// interpret untrusted configuration, alternates and external gitdirs.
fn read_metadata(dir: &Dir, name: &str, limit: u64) -> io::Result<String> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_std::fs::OpenOptions;
    if !dir.symlink_metadata(name)?.is_file() {
        return Err(invalid());
    }
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &opts)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(invalid());
    }
    Ok(text)
}

fn loose_ref(repo: &Dir, name: &str) -> io::Result<String> {
    let mut dir = repo.try_clone()?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return read_metadata(&dir, part, 4096);
        }
        dir = dir.open_dir_nofollow(part)?;
    }
    Err(invalid())
}

fn branch(repo: &Dir, name: &str) -> io::Result<String> {
    if !name.starts_with("refs/heads/")
        || name.contains("..")
        || name
            .split('/')
            .any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock"))
        || name
            .bytes()
            .any(|b| b.is_ascii_control() || b" ~^:?*[\\ ".contains(&b))
    {
        return Err(invalid());
    }
    match loose_ref(repo, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        other => return other,
    }
    let packed = read_metadata(repo, "packed-refs", 8 * 1024 * 1024)?;
    let mut matches = packed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, key)| *key == name);
    let (id, _) = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some() {
        return Err(invalid());
    }
    Ok(id.to_owned())
}

fn commit(repo: &Dir) -> io::Result<String> {
    match repo.symlink_metadata("commondir") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        _ => return Err(invalid()),
    }
    repo.open_dir_nofollow("objects")?;
    repo.open_dir_nofollow("refs")?;
    let head = read_metadata(repo, "HEAD", 4096)?;
    let value = if let Some(name) = head.trim_end().strip_prefix("ref: ") {
        branch(repo, name)?
    } else {
        head
    };
    let hash = value.trim_end();
    if !matches!(hash.len(), 40 | 64)
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        || hash.bytes().all(|b| b == b'0')
    {
        return Err(invalid());
    }
    Ok(hash.to_ascii_lowercase())
}

fn stage(data: &Dir) -> io::Result<Staging> {
    match data.create_dir("artifacts") {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        other => other?,
    }
    data.open(".")?.sync_all()?;
    let store = data.open_dir_nofollow("artifacts")?;
    let name = uuid::Uuid::new_v4().to_string();
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use cap_std::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    store.create_dir_with(&name, &builder)?;
    Ok(Staging {
        store,
        name,
        published: false,
    })
}

pub(crate) fn prepare(
    db: &Db,
    source: &str,
    kind: Option<SnapshotKind>,
) -> Result<Prepared, GraphError> {
    let roots = db.command_workspace.as_ref().ok_or(GraphError::Invalid)?;
    let data = db.command_data_path.as_ref().ok_or(GraphError::Invalid)?;
    build(&roots.0, &roots.1, data, Path::new(source), kind).map_err(|_| GraphError::Invalid)
}

fn build(
    root: &Dir,
    data: &Dir,
    path: &Path,
    source: &Path,
    kind: Option<SnapshotKind>,
) -> io::Result<Prepared> {
    let src = source_dir(root, source, data)?;
    let git = match kind {
        Some(SnapshotKind::Git) => true,
        Some(SnapshotKind::Dir) => false,
        None => match src.symlink_metadata(".git") {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        },
    };
    let repo = git.then(|| src.open_dir_nofollow(".git")).transpose()?;
    let head = repo.as_ref().map(commit).transpose()?;
    let staging = stage(data)?;
    let dst = staging.store.open_dir_nofollow(&staging.name)?;
    let snapshot = path.join("artifacts").join(&staging.name);
    let entries = copy_manifest(&src, &dst, git, Some(&data.dir_metadata()?))?;
    // Persist nested directory entries before publishing their root.
    let parents = entries
        .iter()
        .flat_map(|e| Path::new(&e.path).ancestors().skip(1))
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<std::collections::BTreeSet<_>>();
    for dir in parents.iter().rev() {
        dst.open(dir)?.sync_all()?;
    }
    dst.open(".")?.sync_all()?;
    staging.store.open(".")?.sync_all()?;
    let named = Dir::open_ambient_dir(&snapshot, cap_std::ambient_authority())?.dir_metadata()?;
    let pinned = dst.dir_metadata()?;
    if named.dev() != pinned.dev() || named.ino() != pinned.ino() {
        return Err(invalid());
    }
    let tree = revision_hash(&entries);
    let hash = if let Some(commit_id) = head {
        if commit(&src.open_dir_nofollow(".git")?)? != commit_id {
            return Err(invalid());
        }
        format!("git:{commit_id}:{tree}")
    } else {
        tree
    };
    Ok(Prepared {
        staging,
        metadata: SnapshotMetadata {
            hash,
            manifest: serde_json::to_string(&entries)?,
            source: source.to_owned(),
            path: snapshot,
        },
    })
}
