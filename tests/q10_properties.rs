//! T00 Q10 property tests for the safety properties a refactor
//! must not weaken (T00 rule 3):
//! * workspace confinement: `resolve_inside` never returns a path
//!   outside the root (arbitrary `..`, absolute, unicode inputs);
//! * manifest/revision hashing: deterministic, any byte change to
//!   an entry changes the revision hash, and `compute_manifest`
//!   order (creation order) does not matter;
//! * approval binding: changing tool, args, thread, or call id
//!   changes the bound hash.

use ember::approver::bound_args_hash;
use ember::tools::local::Workspace;
use ember::workflow::{compute_manifest, revision_hash, ManifestEntry};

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
