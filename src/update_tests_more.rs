use super::*;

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
