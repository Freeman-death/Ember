//! Offline by default. Set EMBER_TEST_RELEASE_DIR to a verified fixture root
//! (old/ember, published/*, published.json, latest.json) to replay real assets.
//! The test build runs the updater; the old executable is the replacement target.
use super::*;
use crate::update::{extract_ember, platform_target, sha256_hex};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::thread;

fn synthetic_archive() -> Vec<u8> {
    let script = b"#!/bin/sh\necho ember 0.3.0-rc2\n";
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_size(script.len() as u64);
    header.set_cksum();
    tar.append_data(&mut header, "ember", script.as_slice())
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

struct Fixture {
    release: Value,
    archive: Vec<u8>,
    checksum: Vec<u8>,
}

fn fixture(name: &str, exe: &Path) -> Fixture {
    let sum = format!("{name}.sha256");
    if let Some(root) = std::env::var_os("EMBER_TEST_RELEASE_DIR") {
        let root = PathBuf::from(root);
        let read_json = |file: &str| -> Value {
            serde_json::from_slice(&fs::read(root.join(file)).unwrap()).unwrap()
        };
        let latest = read_json("latest.json");
        let release = read_json("published.json");
        assert_eq!(latest["tag_name"], "v0.2.0");
        assert_eq!(latest["prerelease"], false);
        assert_eq!(release["tag_name"], "v0.3.0-rc2");
        assert_eq!(release["prerelease"], true);
        fs::copy(root.join("old/ember"), exe).unwrap();
        let assets = root.join("published");
        eprintln!("published fixture: latest=v0.2.0; replaying prerelease {name}");
        return Fixture {
            release,
            archive: fs::read(assets.join(name)).unwrap(),
            checksum: fs::read(assets.join(sum)).unwrap(),
        };
    }
    fs::write(exe, b"#!/bin/sh\necho ember 0.2.0\n").unwrap();
    fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
    let archive = synthetic_archive();
    Fixture {
        release: json!({"tag_name":"v0.3.0-rc2", "assets":[{"name":name},{"name":sum}]}),
        checksum: format!("{}  {name}\n", sha256_hex(&archive)).into_bytes(),
        archive,
    }
}

fn respond(listener: &TcpListener, path: &str, body: &[u8]) {
    let (mut socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut lines = BufReader::new(&socket).lines();
    assert_eq!(
        lines.next().unwrap().unwrap(),
        format!("GET {path} HTTP/1.1")
    );
    for line in lines {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }
        assert!(!line.to_ascii_lowercase().starts_with("authorization:"));
    }
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
}

fn version(exe: &Path, expected: &str) {
    let out = Command::new(exe)
        .env_clear()
        .arg("--version")
        .output()
        .unwrap();
    eprintln!(
        "--version exit={:?} {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim()
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        format!("ember {expected}")
    );
}

#[tokio::test]
async fn local_release_http() {
    if let Ok(case) = std::env::var("EMBER_TEST_UPDATE_CASE") {
        let base = std::env::var("EMBER_TEST_API_BASE").unwrap();
        assert!(base.starts_with("http://127.0.0.1:"));
        assert_eq!(
            test_latest_url(),
            format!("{base}/repos/{REPO_SLUG}/releases/latest")
        );
        let exe = std::env::current_dir().unwrap().join("ember");
        let smoke = |path: &Path, expected: &str| {
            smoke_check(path, expected)?;
            if path == exe {
                // Hold the new inode until the parent has observed it, even on busy CI.
                let start = std::time::Instant::now();
                while !Path::new("observed").exists() {
                    assert!(start.elapsed() < Duration::from_secs(10));
                    thread::sleep(Duration::from_millis(1));
                }
            }
            if case == "rollback" && path == exe {
                return Err("injected post-install failure".into());
            }
            Ok(())
        };
        let check = case.starts_with("check");
        let current = if case == "force" {
            "0.3.0-rc2"
        } else {
            "0.2.0"
        };
        let result = run_update_at(current, &exe, check, case.ends_with("force"), &smoke).await;
        std::process::exit(report_update(result));
    }

    assert_eq!(test_latest_url(), RELEASE_LATEST_URL);
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("ember");
    let target = platform_target(std::env::consts::OS, std::env::consts::ARCH).unwrap();
    let name = format!("ember-0.3.0-rc2-{target}.tar.gz");
    let Fixture {
        mut release,
        archive,
        checksum,
    } = fixture(&name, &exe);
    let old = fs::read(&exe).unwrap();
    // Assert the expected payload after HTTP replay, not before the updater
    // has had a chance to report a malformed published archive itself.
    let new = extract_ember(&archive);
    version(&exe, "0.2.0");
    for (case, code, message) in [
        ("check", 0, "update available"),
        ("check-force", 0, "update available"),
        ("mismatch", 1, "checksum mismatch"),
        ("truncated", 1, "tarball"),
        ("rollback", 1, "injected post-install failure"),
        ("retry", 0, "updated ember 0.2.0 -> 0.3.0-rc2"),
        ("force", 0, "(--force)"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        for asset in release["assets"].as_array_mut().unwrap() {
            asset["browser_download_url"] =
                json!(format!("{base}/{}", asset["name"].as_str().unwrap()));
        }
        let body = serde_json::to_vec(&release).unwrap();
        let data = if case == "truncated" {
            &archive[..10]
        } else {
            &archive[..]
        };
        let sum = match case {
            "mismatch" => format!("{}  {name}\n", "0".repeat(64)).into_bytes(),
            "truncated" => format!("{}  {name}\n", sha256_hex(data)).into_bytes(),
            _ => checksum.clone(),
        };
        let inode = fs::metadata(&exe).unwrap().ino();
        let server = thread::spawn({
            let name = name.clone();
            let data = data.to_vec();
            move || {
                respond(
                    &listener,
                    &format!("/repos/{REPO_SLUG}/releases/latest"),
                    &body,
                );
                if !case.starts_with("check") {
                    respond(&listener, &format!("/{name}.sha256"), &sum);
                    respond(&listener, &format!("/{name}"), &data);
                }
            }
        });
        // Isolate the override and remove credentials and proxies. Observe the
        // path throughout replacement, including the rollback rename.
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "update::run::http_tests::local_release_http",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env_clear()
            .env("EMBER_TEST_API_BASE", base)
            .env("EMBER_TEST_UPDATE_CASE", case)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut saw_new = false;
        while child.try_wait().unwrap().is_none() {
            let meta = fs::metadata(&exe).unwrap();
            let size = meta.len() as usize;
            let is_new = new.as_ref().is_ok_and(|bytes| size == bytes.len());
            assert!(size == old.len() || is_new);
            if is_new && meta.ino() != inode && !saw_new {
                fs::write(dir.path().join("observed"), []).unwrap();
                saw_new = true;
            }
            thread::yield_now();
        }
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        eprintln!("{case} exit={:?}: {text}", out.status.code());
        assert_eq!(out.status.code(), Some(code));
        assert!(text.contains(message));
        server.join().unwrap();
        let bak = sibling_with_suffix(&exe, ".bak");
        if matches!(case, "rollback" | "retry" | "force") {
            assert!(saw_new);
            fs::remove_file(dir.path().join("observed")).unwrap();
            if case == "force" {
                assert!(&fs::read(&bak).unwrap() == new.as_ref().unwrap());
                version(&bak, "0.3.0-rc2");
            } else {
                assert!(fs::read(&bak).unwrap() == old);
                version(&bak, "0.2.0");
            }
        } else {
            assert!(!bak.exists());
            assert_eq!(fs::metadata(&exe).unwrap().ino(), inode);
        }
        if matches!(case, "retry" | "force") {
            assert!(&fs::read(&exe).unwrap() == new.as_ref().unwrap());
            version(&exe, "0.3.0-rc2");
        } else {
            assert!(fs::read(&exe).unwrap() == old);
            version(&exe, "0.2.0");
        }
    }
}
