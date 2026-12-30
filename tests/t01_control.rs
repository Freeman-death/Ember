//! T01 slice 5 acceptance tests — real control-socket round trips only.
//!
//! Two shapes are exercised:
//!
//! * the shipped `ember daemon` binary (`CARGO_BIN_EXE_ember`) plus the
//!   real client / raw sockets, for the protocol, permissions, follow and
//!   stale-socket behaviour;
//! * a re-entered child (`daemon_child_process`, gated on
//!   `T01_CTL_CHILD=1`) that runs the shipping `ember::daemon::Daemon`
//!   with a recording handler and — for the pause-strength tests — a
//!   [`SimTurn`] `TurnRunner` that simulates an in-flight tool call, so
//!   the soft/hard distinction is observable over the socket.
//!
//! Proving tests (issue #24 acceptance):
//! * `socket_mode_is_0600`
//! * `socket_non_owner_connect_is_refused`
//! * `request_id_and_malformed_json_handling`
//! * `paused_run_pending_then_resume_in_id_order`
//! * `global_pause_status_and_resume`
//! * `soft_pause_finishes_tool`
//! * `hard_pause_interrupts_immediately`
//! * `events_follow_stream_and_disconnect`
//! * `socket_override_and_stale_socket_recovery`

use ember::approver::{Approver, PolicyApprover};
use ember::config::{AppConfig, BudgetConfig};
use ember::daemon::client::{self, ClientError};
use ember::daemon::control::TurnRunner;
use ember::daemon::protocol::{self, Request, RequestEnvelope, ResponseEnvelope, StatusResult};
use ember::daemon::{Daemon, DaemonConfig};
use ember::dispatcher::{
    DaemonCtx, DispatcherConfig, EventHandler, HandlerOutcome, HandlerRegistry,
};
use ember::store::{now_unix, Db, EnqueueResult, EventRecord, NewEvent, EVENT_STATUS_PENDING};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

// ---------------------------------------------------------------- helpers

fn ember_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ember"))
}

fn test_exe() -> PathBuf {
    std::env::current_exe().expect("current test exe")
}

fn short_data_dir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("t01ctl-{name}-"))
        .tempdir()
        .expect("data dir")
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join("ember.sock")
}

fn open_db(dir: &Path) -> Db {
    Db::open(&dir.join("ember.db")).expect("open daemon database")
}

fn enqueue(dir: &Path, run_id: Option<&str>, kind: &str, dedup: &str) -> i64 {
    let db = open_db(dir);
    let event = NewEvent::new(run_id.map(str::to_string), kind, "{}", dedup, now_unix());
    match db.enqueue_event(&event).expect("enqueue event") {
        EnqueueResult::Inserted(id) => id,
        EnqueueResult::Duplicate => panic!("duplicate dedup key {dedup}"),
    }
}

fn state(dir: &Path, key: &str) -> Option<String> {
    open_db(dir).get_daemon_state(key).expect("read state")
}

fn wait_until<F: FnMut() -> bool>(what: &str, timeout: Duration, mut probe: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if probe() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

/// Spawn `ember daemon --foreground` against `dir`, with extra env.
fn spawn_shipped_daemon(dir: &Path, extra: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(ember_bin());
    cmd.arg("daemon")
        .arg("--foreground")
        .env("EMBER_DATA_DIR", dir)
        .env("EMBER_DB", dir.join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_DAEMON_DRAIN_SECS", "5")
        .env("EMBER_DISPATCH_CONCURRENCY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn ember daemon")
}

/// A socket path exists before listen and can outlive its daemon.
fn socket_ready(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn wait_for_socket(dir: &Path) -> PathBuf {
    let path = socket_path(dir);
    wait_until("control socket", Duration::from_secs(60), || {
        socket_ready(&path)
    });
    path
}

fn send_sigterm(child: &Child) {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .expect("run kill -TERM");
    assert!(status.success(), "kill -TERM failed: {status:?}");
}

fn wait_exit(mut child: Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("daemon subprocess did not exit within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn stop_daemon(child: Child) {
    send_sigterm(&child);
    wait_exit(child, Duration::from_secs(30));
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Send one request over a fresh client and return the terminal frame.
fn call(path: &Path, id: &str, cmd: Request) -> ResponseEnvelope {
    let frames = rt()
        .block_on(client::run_command(path, id, cmd))
        .expect("control command");
    frames.into_iter().last().expect("a terminal frame")
}

fn status_of(path: &Path) -> StatusResult {
    let frames = rt()
        .block_on(client::run_command(path, "status-id", Request::Status))
        .expect("status");
    let value = client::reply_value(&frames).expect("status reply");
    serde_json::from_value(value).expect("status result")
}

/// Open a raw connection, write `line`, read one response line back.
///
/// The server replies as soon as an oversized line exceeds the bound.
/// macOS may report a disconnected writer before the unread reply is
/// consumed. Require the typed refusal in that case, and propagate all
/// write failures on ordinary requests.
fn raw_roundtrip(path: &Path, line: &str) -> String {
    rt().block_on(async {
        let mut stream = UnixStream::connect(path).await.expect("connect");
        let sent = stream.write_all(line.as_bytes()).await;
        if let Err(e) = &sent {
            use std::io::ErrorKind::{BrokenPipe, NotConnected};
            assert!(
                line.trim_end_matches('\n').len() > protocol::MAX_REQUEST_BYTES
                    && matches!(e.kind(), BrokenPipe | NotConnected),
                "write request: {e}"
            );
        } else {
            stream.flush().await.expect("flush request");
        }
        let mut reader = BufReader::new(stream);
        let mut text = String::new();
        reader.read_line(&mut text).await.expect("read response");
        if sent.is_err() {
            let frame: ResponseEnvelope = serde_json::from_str(&text).expect("oversized reply");
            assert!(matches!(
                frame.body,
                protocol::Response::Error {
                    code: protocol::ErrorCode::PayloadTooLarge,
                    ..
                }
            ));
        }
        text
    })
}

// ------------------------------------------------------------------ tests

/// Acceptance: the socket file is owner-only (0600).
#[test]
fn socket_mode_is_0600() {
    let dir = short_data_dir("mode");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&path)
            .expect("stat socket")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode, 0o600, "socket must be owner-only, got {mode:o}");
    stop_daemon(child);
}

/// Acceptance: a non-owner cannot connect.
///
/// The test process and the daemon share a uid, so a genuine "other
/// user" is not available without root. The kernel decides AF_UNIX
/// `connect` through the socket inode's write permission, exactly the
/// `other` class that is zero at mode 0600 — so clearing the owner's
/// write bit reproduces the non-owner case: the kernel must refuse the
/// connect, and it must refuse it as a *permission* error, not as
/// "no daemon" (which is what a missing socket yields).
#[test]
fn socket_non_owner_connect_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = short_data_dir("perm");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());

    // Sanity: the owner can connect.
    assert!(status_of(&path).pid > 0);

    // Remove write permission entirely (what every non-owner sees).
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    let err = rt()
        .block_on(client::ControlClient::connect(&path))
        .expect_err("connect without write permission must fail");
    assert!(
        matches!(err, ClientError::Connect),
        "a permission refusal is distinct from 'not running', got {err:?}"
    );
    // A raw connect sees EACCES specifically.
    let io_err = rt()
        .block_on(UnixStream::connect(&path))
        .expect_err("raw connect must fail");
    assert_eq!(
        io_err.kind(),
        std::io::ErrorKind::PermissionDenied,
        "kernel must refuse with EACCES, got {io_err:?}"
    );
    // Restore and confirm the owner is served again.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore");
    assert!(status_of(&path).pid > 0);
    stop_daemon(child);
}

/// Acceptance: caller-supplied `id` is echoed; malformed / oversized /
/// version-mismatched lines each get a typed error, and the connection
/// survives a bad frame.
#[test]
fn request_id_and_malformed_json_handling() {
    let dir = short_data_dir("proto");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());

    // A good request echoes the caller's id verbatim.
    let good = raw_roundtrip(&path, "{\"v\":3,\"id\":\"abc-123\",\"cmd\":\"status\"}\n");
    let frame: ResponseEnvelope = serde_json::from_str(good.trim_end()).expect("frame parses");
    assert_eq!(frame.id, "abc-123");
    assert!(matches!(frame.body, protocol::Response::Reply { .. }));

    // Malformed JSON and an unknown command are both BadRequest, and the
    // id is best-effort recovered when present.
    let bad = raw_roundtrip(&path, "this is not json\n");
    assert!(
        bad.contains("\"code\":\"bad_request\""),
        "malformed line must answer bad_request, got {bad}"
    );
    let unknown = raw_roundtrip(&path, "{\"v\":3,\"id\":\"u1\",\"cmd\":\"nope\"}\n");
    assert!(
        unknown.contains("\"code\":\"bad_request\""),
        "got {unknown}"
    );
    assert!(
        unknown.contains("\"id\":\"u1\""),
        "id recovered, got {unknown}"
    );

    // An old client receives an explicit protocol-version mismatch.
    let mismatch = raw_roundtrip(&path, "{\"v\":1,\"id\":\"v9\",\"cmd\":\"status\"}\n");
    assert!(
        mismatch.contains("\"code\":\"version_mismatch\""),
        "got {mismatch}"
    );

    let frame: ResponseEnvelope = serde_json::from_str(&mismatch).expect("mismatch frame");
    assert_eq!(frame.v, protocol::PROTOCOL_VERSION);
    assert_eq!(frame.id, "v9");

    let old_tui = raw_roundtrip(
        &path,
        "{\"v\":2,\"id\":\"old-tui\",\"cmd\":\"session.attach\",\"client_id\":\"old\"}\n",
    );
    let frame: ResponseEnvelope = serde_json::from_str(&old_tui).expect("old client frame");
    assert_eq!(frame.v, protocol::PROTOCOL_VERSION);
    assert_eq!(frame.id, "old-tui");
    assert!(matches!(
        frame.body,
        protocol::Response::Error {
            code: protocol::ErrorCode::VersionMismatch,
            ..
        }
    ));

    // Oversized line is rejected with payload_too_large.
    let huge = format!(
        "{{\"v\":3,\"id\":\"big\",\"cmd\":\"{}\"}}\n",
        "x".repeat(100_000)
    );
    let oversized = raw_roundtrip(&path, &huge);
    assert!(
        oversized.contains("\"code\":\"payload_too_large\""),
        "got {oversized}"
    );

    // The daemon is still healthy after the bad frames.
    assert!(status_of(&path).pid > 0);
    stop_daemon(child);
}

/// Acceptance: a paused run's events stay `pending`; resume processes
/// them in `id` order.
#[test]
fn paused_run_pending_then_resume_in_id_order() {
    let dir = short_data_dir("paused");
    let mut cmd = child_command(dir.path(), "control");
    let child = cmd.spawn().expect("spawn child");
    let path = wait_for_socket(dir.path());

    // Pause the run *before* its events exist.
    call(
        &path,
        "p1",
        Request::RunPause {
            run_id: "r1".into(),
            now: false,
        },
    );
    assert!(status_of(&path).paused_runs.contains(&"r1".to_string()));

    let ids: Vec<i64> = (0..3)
        .map(|i| enqueue(dir.path(), Some("r1"), "test.ctl", &format!("ctl-{i}")))
        .collect();

    // While paused: still pending, nothing processed. The shipped
    // dispatcher (slice 3) claims a batch then releases run-paused rows
    // back to `pending` within the same tick, so poll briefly for the
    // settled state instead of sampling one instant mid-tick.
    wait_until(
        "paused events settle to pending",
        Duration::from_secs(30),
        || {
            ids.iter().all(|id| {
                open_db(dir.path())
                    .get_event(*id)
                    .ok()
                    .flatten()
                    .map(|row| row.status == EVENT_STATUS_PENDING)
                    .unwrap_or(false)
            })
        },
    );
    std::thread::sleep(Duration::from_millis(300));
    // Settled state again (bounded wait, not a point sample: under
    // full-suite load a tick's claim->release window can stretch).
    wait_until(
        "paused events still pending",
        Duration::from_secs(30),
        || {
            ids.iter().all(|id| {
                open_db(dir.path())
                    .get_event(*id)
                    .ok()
                    .flatten()
                    .map(|row| row.status == EVENT_STATUS_PENDING && row.attempts == 0)
                    .unwrap_or(false)
            })
        },
    );
    assert_eq!(state(dir.path(), "processed.order"), None);

    // Resume: processed in id order.
    call(
        &path,
        "p2",
        Request::RunResume {
            run_id: "r1".into(),
        },
    );
    wait_until(
        "events processed after resume",
        Duration::from_secs(30),
        || {
            state(dir.path(), "processed.order")
                .map(|order| order.split(',').count() == ids.len())
                .unwrap_or(false)
        },
    );
    let expected = ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        state(dir.path(), "processed.order").as_deref(),
        Some(expected.as_str()),
        "resume must process in id order"
    );
    stop_daemon(child);
}

/// Acceptance: global pause blocks all runs and `status` reports it.
#[test]
fn global_pause_status_and_resume() {
    let dir = short_data_dir("global");
    let mut cmd = child_command(dir.path(), "control");
    let child = cmd.spawn().expect("spawn child");
    let path = wait_for_socket(dir.path());

    call(&path, "g1", Request::GlobalPause);
    assert!(
        status_of(&path).global_paused,
        "status must report the global pause"
    );

    let ids: Vec<i64> = (0..2)
        .map(|i| enqueue(dir.path(), Some("g-run"), "test.ctl", &format!("g-{i}")))
        .collect();
    std::thread::sleep(Duration::from_millis(600));
    for id in &ids {
        assert_eq!(
            open_db(dir.path())
                .get_event(*id)
                .expect("event")
                .expect("row")
                .status,
            EVENT_STATUS_PENDING,
            "global pause blocks every run"
        );
    }
    assert_eq!(state(dir.path(), "processed.order"), None);

    call(&path, "g2", Request::GlobalResume);
    assert!(!status_of(&path).global_paused);
    wait_until(
        "events processed after global resume",
        Duration::from_secs(30),
        || {
            state(dir.path(), "processed.order")
                .map(|order| order.split(',').count() == ids.len())
                .unwrap_or(false)
        },
    );
    stop_daemon(child);
}

/// Acceptance (D5): a soft pause lets the in-flight tool call finish,
/// then interrupts.
#[test]
fn soft_pause_finishes_tool() {
    let dir = short_data_dir("soft");
    let mut cmd = child_command(dir.path(), "turn");
    let child = cmd.spawn().expect("spawn child");
    let path = wait_for_socket(dir.path());

    // Arm the simulated turn, then pause softly while its tool is running.
    open_db(dir.path())
        .set_daemon_state("turn.begin", "1")
        .expect("arm turn");
    call(
        &path,
        "s1",
        Request::RunPause {
            run_id: "r-soft".into(),
            now: false,
        },
    );
    wait_until("soft interrupt delivered", Duration::from_secs(30), || {
        state(dir.path(), "turn.interrupted_soft").is_some()
    });
    // The tool finished *before* the interrupt (soft strength).
    assert!(
        state(dir.path(), "tool.finished").is_some(),
        "soft pause must let the in-flight tool finish"
    );
    assert_eq!(
        state(dir.path(), "tool.aborted"),
        None,
        "soft pause must not abort the tool"
    );
    stop_daemon(child);
}

/// Acceptance (D5): `pause --now` interrupts immediately — the tool is
/// aborted mid-call and no tool completion is recorded.
#[test]
fn hard_pause_interrupts_immediately() {
    let dir = short_data_dir("hard");
    let mut cmd = child_command(dir.path(), "turn");
    let child = cmd.spawn().expect("spawn child");
    let path = wait_for_socket(dir.path());

    open_db(dir.path())
        .set_daemon_state("turn.begin", "1")
        .expect("arm turn");
    // The simulated tool runs for a long time; `--now` must cut it short.
    let started = Instant::now();
    let reply = call(
        &path,
        "h1",
        Request::RunPause {
            run_id: "r-hard".into(),
            now: true,
        },
    );
    assert!(matches!(reply.body, protocol::Response::Reply { .. }));
    wait_until("hard interrupt delivered", Duration::from_secs(30), || {
        state(dir.path(), "turn.interrupted_now").is_some()
    });
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "hard pause must not wait for the in-flight tool, took {elapsed:?}"
    );
    assert!(
        state(dir.path(), "tool.aborted").is_some(),
        "hard pause must abort the in-flight tool"
    );
    assert_eq!(
        state(dir.path(), "tool.finished"),
        None,
        "hard pause must not let the tool complete"
    );
    // The interruption was persisted, and the run is paused.
    assert!(state(dir.path(), "run_interrupted:r-hard").is_some());
    assert!(status_of(&path).paused_runs.contains(&"r-hard".to_string()));
    stop_daemon(child);
}

/// Acceptance: `events --follow` streams frames under one `id` and ends
/// cleanly when the client disconnects.
#[test]
fn events_follow_stream_and_disconnect() {
    let dir = short_data_dir("follow");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let id1 = enqueue(dir.path(), Some("fr"), "test.ctl", "f1");
    let id2 = enqueue(dir.path(), Some("fr"), "test.ctl", "f2");

    rt().block_on(async {
        let mut stream = UnixStream::connect(&path).await.expect("connect");
        let line = protocol::to_line(&RequestEnvelope::new(
            "follow-1",
            Request::EventsTail {
                run_id: None,
                follow: true,
            },
        ))
        .expect("encode");
        stream.write_all(line.as_bytes()).await.expect("write");
        stream.flush().await.expect("flush");
        let mut reader = BufReader::new(stream);

        // Two stream frames, sharing the request id.
        let mut seen = Vec::new();
        for _ in 0..2 {
            let mut text = String::new();
            reader.read_line(&mut text).await.expect("read frame");
            let frame: ResponseEnvelope = serde_json::from_str(text.trim_end()).expect("frame");
            assert_eq!(frame.id, "follow-1", "every stream frame shares the id");
            match frame.body {
                protocol::Response::Stream { event } => seen.push(event.id),
                other => panic!("expected a stream frame, got {other:?}"),
            }
        }
        assert_eq!(seen, vec![id1, id2], "streamed in id order");
        // Dropping the client half ends the stream; the daemon must
        // survive and keep serving.
        drop(reader);
    });

    // Non-follow tail returns the events as a reply.
    let reply = call(
        &path,
        "tail-1",
        Request::EventsTail {
            run_id: Some("fr".into()),
            follow: false,
        },
    );
    let value = match reply.body {
        protocol::Response::Reply { result } => result,
        other => panic!("expected a reply, got {other:?}"),
    };
    assert_eq!(value["events"].as_array().map(Vec::len), Some(2));

    // Still healthy after the disconnect.
    assert!(status_of(&path).pid > 0);
    stop_daemon(child);
}

/// Acceptance: `EMBER_DAEMON_SOCKET` overrides the path, and a stale
/// socket left by a dead daemon is recovered on the next start.
#[test]
fn socket_override_and_stale_socket_recovery() {
    let dir = short_data_dir("stale");
    let custom = dir.path().join("custom.sock");
    let custom_str = custom.to_str().expect("utf8 path");

    // First start with the override: the custom path is bound, the
    // default is not.
    let child = spawn_shipped_daemon(dir.path(), &[("EMBER_DAEMON_SOCKET", custom_str)]);
    wait_until("custom socket", Duration::from_secs(60), || {
        socket_ready(&custom)
    });
    assert!(
        !socket_path(dir.path()).exists(),
        "the default path must not be used when overridden"
    );
    assert_eq!(status_of(&custom).socket, custom_str);
    // SIGKILL: the daemon cannot clean up, so the socket file goes stale
    // (a clean SIGTERM would remove it — that path is asserted below).
    let kill = Command::new("kill")
        .arg("-9")
        .arg(child.id().to_string())
        .status()
        .expect("run kill -9");
    assert!(kill.success(), "kill -9 failed: {kill:?}");
    wait_exit(child, Duration::from_secs(30));

    // A daemon that died without cleanup: the socket file lingers but
    // refuses connections.
    assert!(
        custom.exists(),
        "the socket file survives a killed daemon (stale)"
    );
    assert!(!socket_ready(&custom), "a stale path is not ready");
    let refused = rt()
        .block_on(client::ControlClient::connect(&custom))
        .expect_err("a stale socket refuses the connection");
    assert!(matches!(refused, ClientError::NotRunning), "{refused:?}");

    // Next start recovers: it clears the stale file and binds again.
    let child = spawn_shipped_daemon(dir.path(), &[("EMBER_DAEMON_SOCKET", custom_str)]);
    wait_until("recovered socket", Duration::from_secs(60), || {
        rt().block_on(client::ControlClient::connect(&custom))
            .is_ok()
    });
    assert!(status_of(&custom).pid > 0);
    stop_daemon(child);
    assert!(
        !custom.exists(),
        "the owned socket is removed on clean shutdown"
    );
}

// ---------------------------------------------- QA regression tests (#24 C2)

/// QA regression: a non-UTF-8 line is answered `bad_request` and the
/// SAME connection stays usable afterwards (server must not drop or
/// desync on hostile bytes).
#[test]
fn non_utf8_line_gets_bad_request_and_connection_survives() {
    let dir = short_data_dir("utf8");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut stream = UnixStream::connect(&path).await.expect("connect");
        stream
            .write_all(&[0xff, 0xfe, b'\n'])
            .await
            .expect("write non-utf8");
        stream.flush().await.expect("flush");
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut text = String::new();
        reader.read_line(&mut text).await.expect("read error");
        assert!(
            text.contains("\"code\":\"bad_request\""),
            "non-UTF8 line must answer bad_request, got {text}"
        );
        // Same connection: a valid request is still served.
        write_half
            .write_all(b"{\"v\":3,\"id\":\"after-utf8\",\"cmd\":\"status\"}\n")
            .await
            .expect("write valid after bad");
        write_half.flush().await.expect("flush valid");
        let mut text = String::new();
        reader.read_line(&mut text).await.expect("read reply");
        assert!(
            text.contains("\"id\":\"after-utf8\"") && text.contains("\"kind\":\"reply\""),
            "connection must survive a non-UTF8 line, got {text}"
        );
    });
    stop_daemon(child);
}

/// QA regression: `runs.list` over the real socket returns the stable
/// empty shape until the `runs` table lands (#28) — never an error.
#[test]
fn runs_list_is_stably_empty_over_socket() {
    let dir = short_data_dir("runslist");
    let child = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let frame = call(&path, "runs-1", Request::RunsList);
    match &frame.body {
        protocol::Response::Reply { result } => {
            assert_eq!(result, &serde_json::json!({ "runs": [] }));
        }
        other => panic!("runs.list must reply, got {other:?}"),
    }
    stop_daemon(child);
}

/// QA regression: `ember status` with no daemon running fails
/// distinctly ("no daemon is running"), exits non-zero, and never
/// opens/creates the database (operational commands are socket-only).
#[test]
fn status_cli_without_daemon_is_distinct_and_opens_no_db() {
    let dir = short_data_dir("nocli");
    let output = Command::new(ember_bin())
        .arg("status")
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .output()
        .expect("run ember status");
    assert!(
        !output.status.success(),
        "status with no daemon must exit non-zero, got {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no daemon is running"),
        "expected distinct not-running error, got: {stderr}"
    );
    assert!(
        !dir.path().join("ember.db").exists(),
        "operational CLI must never open/create the database"
    );
}

// ------------------------------------------------------- child subprocess

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildMode {
    /// Recording handler only (pause-filter tests).
    Control,
    /// Recording handler + a simulated in-flight tool (pause strengths).
    Turn,
}

fn child_command(dir: &Path, mode: &str) -> Command {
    let mut cmd = Command::new(test_exe());
    cmd.arg("--exact")
        .arg("daemon_child_process")
        .arg("--ignored")
        .arg("--nocapture")
        .env("T01_CTL_CHILD", "1")
        .env("T01_CTL_MODE", mode)
        .env("T01_CTL_DATA_DIR", dir)
        .env("EMBER_DATA_DIR", dir)
        .env("EMBER_DB", dir.join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_DAEMON_DRAIN_SECS", "5")
        .env("EMBER_DISPATCH_CONCURRENCY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Records the ids it handled, in order, in `daemon_state.processed.order`.
struct RecordingHandler;

#[async_trait::async_trait]
impl EventHandler for RecordingHandler {
    fn kinds(&self) -> &[&'static str] {
        &["test.ctl"]
    }

    async fn handle(
        &self,
        ev: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>> {
        let current = ctx
            .db
            .get_daemon_state("processed.order")?
            .unwrap_or_default();
        let next = if current.is_empty() {
            ev.id.to_string()
        } else {
            format!("{current},{}", ev.id)
        };
        ctx.db.set_daemon_state("processed.order", &next)?;
        Ok(HandlerOutcome::Done)
    }
}

/// A `TurnRunner` that simulates one long tool call, so the soft/hard
/// pause strengths are observable: soft lets the tool finish, hard
/// aborts it. It writes its own progress only to `daemon_state`.
struct SimTurn {
    soft: Arc<AtomicBool>,
    hard: Arc<tokio::sync::Notify>,
    active: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl TurnRunner for SimTurn {
    fn turn_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    async fn interrupt_soft(&self) -> Result<(), String> {
        self.soft.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn interrupt_now(&self) -> Result<(), String> {
        self.hard.notify_one();
        Ok(())
    }
}

fn bump(db: &Db, key: &str) {
    let current: u64 = db
        .get_daemon_state(key)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let _ = db.set_daemon_state(key, &(current + 1).to_string());
}

/// The simulated turn: waits for `turn.begin`, runs one long tool call,
/// honours a hard abort instantly (cutting the tool short) or a soft
/// interrupt only after the tool completes.
async fn sim_turn_loop(
    db: Db,
    soft: Arc<AtomicBool>,
    hard: Arc<tokio::sync::Notify>,
    active: Arc<AtomicBool>,
) {
    // Arm only when the test flips `turn.begin`.
    loop {
        if db.get_daemon_state("turn.begin").ok().flatten().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    active.store(true, Ordering::SeqCst);
    let tool = Duration::from_millis(1500);
    let completed = tokio::select! {
        _ = tokio::time::sleep(tool) => true,
        _ = hard.notified() => false,
    };
    if completed {
        bump(&db, "tool.finished");
        if soft.load(Ordering::SeqCst) {
            bump(&db, "turn.interrupted_soft");
        }
    } else {
        bump(&db, "tool.aborted");
        bump(&db, "turn.interrupted_now");
    }
    active.store(false, Ordering::SeqCst);
}

fn child_app_config(data_dir: PathBuf) -> AppConfig {
    AppConfig {
        db_path: data_dir.join("ember.db"),
        workspace: data_dir.join("workspace"),
        user_skills_dir: data_dir.join("skills"),
        data_dir,
        fake_model: true,
        permission_mode: "deny".to_string(),
        settings: Arc::new(std::sync::Mutex::new(Default::default())),
        budget: BudgetConfig::default(),
    }
}

fn run_child(data_dir: PathBuf, mode: ChildMode) -> i32 {
    let app = child_app_config(data_dir.clone());
    let dispatcher = DispatcherConfig {
        poll_interval: Duration::from_millis(25),
        ..DispatcherConfig::from_env()
    };
    let config = DaemonConfig::from_env(app.data_dir.clone(), dispatcher);
    let approver: Arc<dyn Approver> = Arc::new(PolicyApprover {
        mode: "deny".to_string(),
        audit_path: Some(app.data_dir.join("approvals.log")),
    });
    let mut registry = HandlerRegistry::new();
    let handler: Arc<dyn EventHandler> = Arc::new(RecordingHandler);
    registry.register(&handler);

    let runner: Option<Arc<dyn TurnRunner>> = match mode {
        ChildMode::Control => None,
        ChildMode::Turn => {
            let soft = Arc::new(AtomicBool::new(false));
            let hard = Arc::new(tokio::sync::Notify::new());
            let active = Arc::new(AtomicBool::new(false));
            // The simulated turn runs on its own thread/runtime and opens
            // the database once the daemon has migrated it (the socket
            // appears only after migrations).
            let db_path = app.db_path.clone();
            let socket = config.control.socket_path.clone();
            let loop_soft = Arc::clone(&soft);
            let loop_hard = Arc::clone(&hard);
            let loop_active = Arc::clone(&active);
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("turn runtime");
                rt.block_on(async move {
                    while !socket.exists() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let db = match Db::open(&db_path) {
                        Ok(db) => db,
                        Err(_) => return,
                    };
                    sim_turn_loop(db, loop_soft, loop_hard, loop_active).await;
                });
            });
            Some(Arc::new(SimTurn { soft, hard, active }))
        }
    };

    let daemon = match Daemon::open_with_runner(config, app, registry, approver, runner) {
        Ok(daemon) => daemon,
        Err(e) => {
            eprintln!("daemon child: {e}");
            return 1;
        }
    };
    match daemon.run() {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("daemon child: {e}");
            1
        }
    }
}

/// Subprocess entry point. Inert (and ignored by a normal `cargo test`)
/// unless the parent set `T01_CTL_CHILD=1`.
#[test]
#[ignore = "subprocess entry point for the control acceptance tests above"]
fn daemon_child_process() {
    if std::env::var("T01_CTL_CHILD").is_err() {
        return;
    }
    let dir = std::env::var("T01_CTL_DATA_DIR").expect("child data dir");
    let mode = match std::env::var("T01_CTL_MODE").as_deref() {
        Ok("turn") => ChildMode::Turn,
        Ok("control") => ChildMode::Control,
        other => panic!("bad child mode {other:?}"),
    };
    std::process::exit(run_child(PathBuf::from(dir), mode));
}

#[test]
fn events_cli_returns_latest_two_hundred_in_order() {
    let dir = short_data_dir("latest");
    let db = open_db(dir.path());
    db.set_global_paused(true).unwrap();
    for i in 1..=201 {
        db.enqueue_event(&NewEvent::new(
            None,
            "fixture",
            "{}",
            format!("tail-{i}"),
            1,
        ))
        .unwrap();
    }
    let child = spawn_shipped_daemon(dir.path(), &[]);
    wait_for_socket(dir.path());
    let output = Command::new(ember_bin())
        .arg("events")
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .output()
        .unwrap();
    stop_daemon(child);
    assert!(output.status.success(), "{output:?}");
    let ids: Vec<_> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_i64()
                .unwrap()
        })
        .collect();
    assert_eq!(ids, (2..=201).collect::<Vec<_>>());
}

#[test]
fn large_events_reply_returns_all_rows_in_order() {
    let dir = short_data_dir("large-events");
    let db = open_db(dir.path());
    db.set_global_paused(true).expect("pause dispatcher");
    let mut expected = Vec::new();
    for index in 0..200 {
        let len = if index == 77 { 70_000 } else { 256 };
        let payload = serde_json::json!({ "text": "\"\\☃".repeat(len / 4) }).to_string();
        let event = NewEvent::new(None, "fixture", &payload, format!("large-{index}"), 1);
        let EnqueueResult::Inserted(id) = db.enqueue_event(&event).expect("enqueue") else {
            panic!("distinct event must be inserted");
        };
        expected.push((id, payload));
    }
    let daemon = spawn_shipped_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let reply = rt().block_on(client::run_command(
        &path,
        "large-events",
        Request::EventsTail {
            run_id: None,
            follow: false,
        },
    ));
    stop_daemon(daemon);
    let frames = reply.expect("receive large event reply");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].id, "large-events");
    let reply_bytes = serde_json::to_vec(&frames[0]).expect("encode reply").len();
    eprintln!("large event reply: {reply_bytes} encoded bytes");
    assert!(reply_bytes > 128 * 1024);
    let result = client::reply_value(&frames).expect("event reply");
    let rows = result["events"].as_array().expect("event rows");
    let actual: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["id"].as_i64().expect("event id"),
                row["payload_json"]
                    .as_str()
                    .expect("event payload")
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(actual, expected);
}
