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
            block[range].copy_from_slice(val.as_bytes());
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
