//! T00 Q10 property tests for the safety properties a refactor
//! must not weaken (T00 rule 3):
//! * workspace confinement: `resolve_inside` never returns a path
//!   outside the root (arbitrary `..`, absolute, unicode inputs), and
//!   (T00b B3) the confined I/O path the file tools actually use —
//!   workspace root `Dir` handle + root-relative paths — never reads,
//!   writes, or lists outside the root either, including through
//!   symlinks planted inside the workspace;
//! * manifest/revision hashing: deterministic, any byte change to
//!   an entry changes the revision hash, and `compute_manifest`
//!   order (creation order) does not matter;
//! * approval binding: changing tool, args, thread, or call id
//!   changes the bound hash.

use ember::approver::bound_args_hash;
use ember::tools::local::Workspace;
use ember::workflow::{compute_manifest, revision_hash, ManifestEntry};

use std::io::Read as _;
use std::path::{Path, PathBuf};

use proptest::prelude::*;

const SEGMENTS: &[&str] = &[
    "..",
    ".",
    "a",
    "b.txt",
    "../outside",
    "é-💥",
    "",
    " ",
    "..hidden",
    "a\\b",
    "x/y",
];

/// Content planted outside the workspace: confined I/O must never
/// return it, and the outside tree must never change.
const OUTSIDE_SENTINEL: &str = "OUTSIDE-SENTINEL-SECRET";

/// Sorted `(relative path, bytes)` snapshot of a tree, for asserting
/// that an operation left everything outside the workspace untouched.
fn snapshot_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else if let Ok(bytes) = std::fs::read(&p) {
                out.push((p.strip_prefix(root).unwrap_or(&p).to_path_buf(), bytes));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

proptest! {
    /// For arbitrary segment soups (and absolute variants), any
    /// accepted resolution stays inside the canonical workspace.
    #[test]
    fn resolve_inside_never_escapes(
        segs in proptest::collection::vec(
            prop_oneof![
                Just(".."), Just("."), Just("a"), Just("b.txt"),
                Just("../outside"), Just("é-💥"), Just(""), Just(" "),
                Just("..hidden"), Just("a\\b"), Just("x/y"), Just("/tmp"),
            ],
            1..6,
        ),
        absolute in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).expect("root");
        let ws = Workspace::new(root);
        let joined = segs.join("/");
        let input = if absolute { format!("/{joined}") } else { joined };
        if let Ok(p) = ws.resolve_inside(&input) {
            prop_assert!(
                p == ws.root || p.starts_with(&ws.root),
                "accepted {:?} resolved outside root {:?}",
                input,
                p
            );
        }
    }

    /// T00b B3 tool-level confinement: for arbitrary segment soups,
    /// every operation the file tools perform through the root `Dir`
    /// handle (write with parent creation, read, list) — via the
    /// confined relative path *and* via the raw relative path handed
    /// straight to the `Dir` — must leave the outside tree byte-identical
    /// and must never surface the outside sentinel content. Symlinks
    /// planted inside the workspace (`link` -> outside dir,
    /// `esc` -> outside file) are in the generation pool.
    #[test]
    fn confined_io_never_escapes(
        segs in proptest::collection::vec(
            prop_oneof![
                Just(".."), Just("."), Just("a"), Just("b.txt"),
                Just("../outside"), Just("é-💥"), Just(""), Just(" "),
                Just("..hidden"), Just("a\\b"), Just("x/y"), Just("/tmp"),
                Just("link"), Just("esc"), Just("secret.txt"),
            ],
            1..6,
        ),
        absolute in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws_root = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&ws_root).expect("ws");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("secret.txt"), OUTSIDE_SENTINEL).expect("outside file");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws_root.join("link")).expect("dir link");
            std::os::unix::fs::symlink(outside.join("secret.txt"), ws_root.join("esc"))
                .expect("file link");
        }
        let ws = Workspace::new(ws_root);
        let before = snapshot_tree(&outside);
        let joined = segs.join("/");
        let input = if absolute { format!("/{joined}") } else { joined.clone() };

        if let Ok(root_dir) = ws.root_dir() {
            // Exercise one candidate path through the handle: parent
            // creation + write, read, and list-with-entry-open (the
            // operations the write/read/edit/list/search tools perform).
            let attempt = |rel: &Path| -> Result<(), TestCaseError> {
                if let Some(parent) = rel.parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = root_dir.create_dir_all(parent);
                    }
                }
                let _ = root_dir.write(rel, b"PWNED");
                if let Ok(content) = root_dir.read_to_string(rel) {
                    prop_assert!(
                        !content.contains(OUTSIDE_SENTINEL),
                        "confined read of {:?} leaked outside content",
                        rel
                    );
                }
                if let Ok(entries) = root_dir.read_dir(rel) {
                    for entry in entries.flatten() {
                        if let Ok(mut f) = entry.open() {
                            let mut s = String::new();
                            if f.read_to_string(&mut s).is_ok() {
                                prop_assert!(
                                    !s.contains(OUTSIDE_SENTINEL),
                                    "confined list entry under {:?} leaked outside content",
                                    rel
                                );
                            }
                        }
                    }
                }
                Ok(())
            };
            // The tool path: resolve inside, then I/O via the handle.
            if let Ok(rel) = ws.confined_relative_path(&input) {
                attempt(&rel)?;
            }
            // The raw path straight to the handle (no resolve gate):
            // the `Dir` traversal itself must confine.
            if !absolute {
                attempt(Path::new(&joined))?;
            }
        }

        prop_assert_eq!(
            snapshot_tree(&outside),
            before.clone(),
            "confined I/O changed the outside tree for input {:?}",
            input
        );
    }

    /// Deterministic + sensitive: same entries -> same hash; flipping
    /// a byte in path/size/sha of one entry changes the hash.
    #[test]
    fn revision_hash_deterministic_and_sensitive(
        tame in proptest::collection::vec(any::<(u8, u64, u8)>(), 1..6),
    ) {
        let entries: Vec<ManifestEntry> = tame
            .iter()
            .enumerate()
            .map(|(i, (a, size, b))| ManifestEntry {
                path: format!("f{i}-{a}.txt"),
                size: *size,
                sha256: format!("{b:02x}"),
            })
            .collect();
        let h1 = revision_hash(&entries);
        prop_assert_eq!(revision_hash(&entries), h1.clone());

        let mut mutated = entries.clone();
        mutated[0].sha256.push('0');
        prop_assert_ne!(revision_hash(&mutated), h1.clone(), "sha mutation");

        let mut mutated = entries.clone();
        mutated[0].size = mutated[0].size.wrapping_add(1);
        prop_assert_ne!(revision_hash(&mutated), h1.clone(), "size mutation");

        let mut mutated = entries;
        mutated[0].path.push('x');
        prop_assert_ne!(revision_hash(&mutated), h1, "path mutation");
    }

    /// Any single-field change invalidates the approval binding hash.
    #[test]
    fn bound_hash_changes_with_any_field(
        tool in ".{0,24}",
        args in ".{0,32}",
        thread in ".{0,16}",
        call in ".{0,16}",
    ) {
        let base = bound_args_hash(&tool, &args, &thread, &call);
        prop_assert_ne!(bound_args_hash(&format!("{tool}x"), &args, &thread, &call), base.as_str(), "tool");
        prop_assert_ne!(bound_args_hash(&tool, &format!("{args}x"), &thread, &call), base.as_str(), "args");
        prop_assert_ne!(bound_args_hash(&tool, &args, &format!("{thread}x"), &call), base.as_str(), "thread");
        prop_assert_ne!(bound_args_hash(&tool, &args, &thread, &format!("{call}x")), base.as_str(), "call id");
    }
}

/// Order independence at the `compute_manifest` level: the sorted
/// manifest of a tree does not depend on file creation order.
#[test]
fn manifest_order_independent_of_creation_order() {
    let make = |order: &[(&str, &str)]| -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, content) in order {
            std::fs::write(dir.path().join(name), content).expect("write");
        }
        let entries = compute_manifest(dir.path()).expect("manifest");
        (dir, revision_hash(&entries))
    };
    let files = [("b.txt", "two"), ("a.txt", "one"), ("c.txt", "three")];
    let (_d1, h1) = make(&files);
    let mut reversed = files;
    reversed.reverse();
    let (_d2, h2) = make(&reversed);
    assert_eq!(h1, h2, "creation order must not change revision hash");

    // And a one-byte content change changes the revision.
    let mutated = [("b.txt", "two"), ("a.txt", "one"), ("c.txt", "threaX")];
    let (_d3, h3) = make(&mutated);
    assert_ne!(h1, h3, "one-byte change must change revision hash");
}

/// Field-boundary shifting must not collide (NUL separators):
/// ("ab","c",..) vs ("a","bc",..) bind differently.
#[test]
fn bound_hash_field_boundaries() {
    assert_ne!(
        bound_args_hash("ab", "c", "t", "1"),
        bound_args_hash("a", "bc", "t", "1")
    );
    assert_ne!(
        bound_args_hash("write", "args", "thread-1", "call-1"),
        bound_args_hash("write", "args", "thread-1", "call-2")
    );
}

#[cfg(unix)]
#[test]
fn symlink_inside_workspace_still_resolves() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().join("ws");
    let real = ws_root.join("real");
    std::fs::create_dir_all(&real).expect("real dir");
    std::fs::write(real.join("f.txt"), "inside").expect("file");
    std::os::unix::fs::symlink(&real, ws_root.join("link")).expect("symlink");
    let ws = Workspace::new(ws_root);
    let resolved = ws
        .resolve_inside("link/f.txt")
        .expect("in-workspace symlink must resolve inside");
    assert!(
        resolved.starts_with(&ws.root),
        "{resolved:?} outside {:?}",
        ws.root
    );
    assert_eq!(
        std::fs::read_to_string(&resolved).expect("read through link"),
        "inside"
    );
}

#[cfg(unix)]
#[test]
fn dangling_symlink_escape_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws_root).expect("ws");
    std::fs::create_dir_all(&outside).expect("outside");
    // Dangling link: target does not exist yet, canonicalize fails —
    // a write through it would create the outside file.
    std::os::unix::fs::symlink(outside.join("new.txt"), ws_root.join("dangling"))
        .expect("dangling link");
    let ws = Workspace::new(ws_root);
    let res = ws.resolve_inside("dangling");
    assert!(
        res.is_err(),
        "dangling symlink escape must be Err, got {res:?}"
    );
}

#[cfg(unix)]
#[test]
fn symlink_escape_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().join("ws");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&ws_root).expect("ws");
    std::fs::create_dir_all(&outside).expect("outside");
    std::fs::write(outside.join("secret.txt"), "nope").expect("outside file");
    std::os::unix::fs::symlink(&outside, ws_root.join("link")).expect("symlink");
    let ws = Workspace::new(ws_root);
    let res = ws.resolve_inside("link/secret.txt");
    assert!(res.is_err(), "symlink escape must be Err, got {res:?}");
    // The segment pool kept for the proptest (documentation value).
    let _ = SEGMENTS;
}

/// T00b B3: the `Dir`-handle I/O path itself (not just `resolve_inside`)
/// refuses escaping symlinks even when handed the raw relative path,
/// and still follows legitimate in-workspace symlinks.
#[cfg(unix)]
#[test]
fn confined_io_rejects_symlink_escape() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws_root = dir.path().join("ws");
    let outside = dir.path().join("outside");
    let real = ws_root.join("real");
    std::fs::create_dir_all(&real).expect("real dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(real.join("f.txt"), "inside").expect("inside file");
    std::fs::write(outside.join("secret.txt"), OUTSIDE_SENTINEL).expect("outside file");
    // Relative in-workspace link: `cap-std` follows it at the Dir layer
    // (absolute links are refused by cap-std even when the target is
    // inside; the tools canonicalize those via `confine` first).
    std::os::unix::fs::symlink("real", ws_root.join("inlink")).expect("in-workspace link");
    std::os::unix::fs::symlink(&outside, ws_root.join("link")).expect("escaping dir link");
    std::os::unix::fs::symlink(outside.join("secret.txt"), ws_root.join("esc"))
        .expect("escaping file link");
    let ws = Workspace::new(ws_root.clone());
    let root_dir = ws.root_dir().expect("root handle");
    let before = snapshot_tree(&outside);

    // Raw relative paths straight to the handle: `cap-std` traversal
    // must refuse the escaping symlinks by itself.
    assert!(
        root_dir.write("link/evil.txt", b"pwned").is_err(),
        "write through escaping dir link must fail at the Dir"
    );
    assert!(
        root_dir.read_to_string("esc").is_err(),
        "read through escaping file link must fail at the Dir"
    );
    assert!(
        root_dir.read_dir("link").is_err(),
        "list through escaping dir link must fail at the Dir"
    );
    // And the tool path (confined_relative_path + handle) agrees.
    assert!(ws.confined_relative_path("link/evil.txt").is_err());
    assert!(ws.confined_relative_path("esc").is_err());

    // Legitimate in-workspace symlinks still work through the handle.
    root_dir
        .write("inlink/new.txt", b"fresh")
        .expect("write through in-workspace link");
    assert_eq!(
        std::fs::read_to_string(real.join("new.txt")).expect("written via link"),
        "fresh"
    );
    assert_eq!(
        root_dir
            .read_to_string("inlink/f.txt")
            .expect("read through in-workspace link"),
        "inside"
    );

    assert_eq!(
        snapshot_tree(&outside),
        before,
        "confined I/O must not change anything outside the workspace"
    );
    assert!(!outside.join("evil.txt").exists());
}
