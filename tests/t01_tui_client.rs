//! T01 slice 6 acceptance tests — TUI client mode behind the socket.
//!
//! Real processes only: the shipped `ember daemon` binary drives the
//! session actor over the real control socket; the in-process stream
//! is a real `Session` on the same scripted (fake) model. Nothing is
//! mocked: attach/detach, prompt serialization, approval routing and
//! the stale/mismatch probe policy are the shipping code paths.
//!
//! Proving tests (issue #25):
//! * `ui_event_wire_roundtrip`
//! * `client_and_inprocess_streams_match`
//! * `attach_reconnect_preserves_session`
//! * `stale_socket_falls_back_live_mismatch_fails`
//! * `approval_bound_hash_roundtrip`
//! * `second_driver_rejected`
//! * `once_and_repl_ignore_daemon_socket`

use ember::agent::Session;
use ember::approver::PolicyApprover;
use ember::config::{AppConfig, BudgetConfig};
use ember::daemon::client::{probe_session, ClientError, SessionClient, SessionEvent};
use ember::daemon::protocol::{
    ApprovalRequestView, ErrorCode, Request, RequestEnvelope, Response, ResponseEnvelope,
    UiEventWire, PROTOCOL_VERSION,
};
use ember::tui::{UiEvent, UiSink, UsageExtra};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- helpers

fn ember_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ember"))
}

fn short_data_dir(name: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("t01tui-{name}-"))
        .tempdir()
        .expect("data dir")
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join("ember.sock")
}

fn wait_until<F: FnMut() -> bool>(what: &str, timeout: Duration, mut probe: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if probe() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

/// Spawn `ember daemon --foreground` against `dir` (fake model).
fn spawn_daemon(dir: &Path, extra: &[(&str, &str)]) -> Child {
    spawn_daemon_in(dir, None, extra)
}

fn spawn_daemon_in(dir: &Path, cwd: Option<&Path>, extra: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(ember_bin());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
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

fn wait_for_socket(dir: &Path) -> PathBuf {
    let path = socket_path(dir);
    wait_until("control socket", Duration::from_secs(60), || path.exists());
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

fn wait_exit(mut child: Child, timeout: Duration) -> std::process::Output {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("collect output");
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
    let out = wait_exit(child, Duration::from_secs(30));
    assert!(
        out.status.success(),
        "daemon exit: {:?}; stderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Collect `UiEvent`s from an attached client until `TurnFinished`.
/// Approvals/snapshots observed en route are returned alongside so
/// approval tests can act on them mid-turn via `on_approval`.
async fn collect_until_turn_finished(
    client: &mut SessionClient,
    timeout_secs: u64,
) -> Vec<UiEvent> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, client.events.recv()).await {
            Ok(Some(SessionEvent::Ui(ev))) => {
                let done = matches!(ev, UiEvent::TurnFinished);
                out.push(ev);
                if done {
                    return out;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("session stream closed before TurnFinished; got {out:?}"),
            Err(_) => panic!("timed out waiting for TurnFinished; got {out:?}"),
        }
    }
}

/// Stable descriptor for stream comparison: durations/usage of
/// `RoundFinished` legitimately differ between runs, everything the
/// issue calls "identical ordering" is kept.
fn describe(ev: &UiEvent) -> String {
    match ev {
        UiEvent::TextDelta(t) => format!("TextDelta({t})"),
        UiEvent::ToolCall { name, summary } => format!("ToolCall({name}:{summary})"),
        UiEvent::ToolResult { name, summary, ok } => {
            format!("ToolResult({name}:{summary}:{ok})")
        }
        UiEvent::ThinkingDelta(t) => format!("ThinkingDelta({t})"),
        UiEvent::Notice(t) => format!("Notice({t})"),
        UiEvent::SubscriptionNotice { name, text } => format!("Sub({name}:{text})"),
        UiEvent::CompactionApplied => "CompactionApplied".into(),
        UiEvent::UserChoiceRequired { prompt } => format!("UserChoice({prompt})"),
        UiEvent::OAuthRequired { url } => format!("OAuth({url})"),
        UiEvent::RoundFinished { .. } => "RoundFinished".into(),
        UiEvent::TurnFinished => "TurnFinished".into(),
    }
}

struct CaptureSink(Arc<Mutex<Vec<UiEvent>>>);

impl UiSink for CaptureSink {
    fn emit(&mut self, event: UiEvent) {
        if let Ok(mut g) = self.0.lock() {
            g.push(event);
        }
    }
}

fn test_app_config(dir: &Path) -> AppConfig {
    AppConfig {
        db_path: dir.join("ember.db"),
        workspace: dir.join("workspace"),
        user_skills_dir: dir.join("skills"),
        data_dir: dir.to_path_buf(),
        fake_model: true,
        permission_mode: "deny".to_string(),
        settings: Arc::new(Mutex::new(Default::default())),
        budget: BudgetConfig::default(),
    }
}

/// Run one prompt through a real in-process `Session` and capture
/// the exact `UiEvent` stream the TUI host would consume. The
/// upstream runtime spawns thread drivers with `spawn_local`, so
/// the session must live inside a `LocalSet` (as the CLI's
/// current-thread runtime provides).
async fn inprocess_stream(dir: &Path, prompt: &str) -> Vec<UiEvent> {
    let dir = dir.to_path_buf();
    let prompt = prompt.to_string();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let captured = Arc::new(Mutex::new(Vec::new()));
            let approver = Arc::new(PolicyApprover {
                mode: "deny".to_string(),
                audit_path: Some(dir.join("approvals.log")),
            });
            let mut session = Session::start(test_app_config(&dir), approver, None, None)
                .await
                .expect("start in-process session");
            session.set_ui_sink(Box::new(CaptureSink(captured.clone())));
            session
                .send_and_drive(&prompt)
                .await
                .expect("in-process turn");
            let events = captured.lock().expect("capture").clone();
            events
        })
        .await
}

/// Serve one `session.init` probe with an incompatible protocol
/// version from a raw socket at `path`, on its own thread.
fn spawn_mismatch_server(path: &Path) {
    let listener = StdUnixListener::bind(path).expect("bind mismatch socket");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let line = match stream.read(&mut buf) {
                Ok(n) => String::from_utf8_lossy(&buf[..n]).into_owned(),
                Err(_) => continue,
            };
            let id = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .unwrap_or_else(|| "probe".to_string());
            let frame = ResponseEnvelope {
                v: PROTOCOL_VERSION + 90,
                id,
                body: Response::Reply {
                    result: serde_json::json!({}),
                },
            };
            let text = ember::daemon::protocol::to_line(&frame).expect("encode frame");
            let _ = stream.write_all(text.as_bytes());
            let _ = stream.flush();
        }
    });
}

// ------------------------------------------------------------------ tests

/// Every `UiEvent` variant survives wire DTO + JSON round trip
/// (modulo whole-millisecond durations, by design).
#[test]
fn ui_event_wire_roundtrip() {
    let events = vec![
        UiEvent::TextDelta("hello".into()),
        UiEvent::ToolCall {
            name: "read".into(),
            summary: "{\"path\":\"x\"}".into(),
        },
        UiEvent::ToolResult {
            name: "read".into(),
            summary: "ok".into(),
            ok: true,
        },
        UiEvent::ThinkingDelta("hm".into()),
        UiEvent::Notice("note".into()),
        UiEvent::SubscriptionNotice {
            name: "child".into(),
            text: "done".into(),
        },
        UiEvent::CompactionApplied,
        UiEvent::UserChoiceRequired {
            prompt: "pick one".into(),
        },
        UiEvent::OAuthRequired {
            url: "https://example.invalid/oauth".into(),
        },
        UiEvent::RoundFinished {
            usage: Some(UsageExtra {
                input_tokens: 11,
                output_tokens: 7,
                cached_input_tokens: 3,
                total_tokens: 14,
            }),
            ttft: Duration::from_millis(42),
            stream: Duration::from_millis(99),
        },
        UiEvent::RoundFinished {
            usage: None,
            ttft: Duration::ZERO,
            stream: Duration::ZERO,
        },
        UiEvent::TurnFinished,
    ];
    for ev in events {
        let wire = UiEventWire::from_event(&ev);
        let line = ember::daemon::protocol::to_line(&wire).expect("encode wire");
        let back: UiEventWire = serde_json::from_str(line.trim()).expect("decode wire");
        assert_eq!(back, wire, "wire roundtrip changed {ev:?}");
        assert_eq!(back.to_event(), ev, "event roundtrip changed {ev:?}");
    }
}

/// The same scripted prompt driven in-process and through the
/// daemon socket produces the same client-side `UiEvent` sequence.
#[test]
fn client_and_inprocess_streams_match() {
    let prompt = "hello slice6 parity";
    let expected: Vec<String> = rt().block_on(async {
        let dir = short_data_dir("inproc");
        inprocess_stream(dir.path(), prompt)
            .await
            .iter()
            .map(describe)
            .collect()
    });
    assert!(
        expected.iter().any(|d| d.contains("Scripted reply to:")),
        "in-process stream sanity: {expected:?}"
    );
    assert_eq!(
        expected.last().map(String::as_str),
        Some("TurnFinished"),
        "in-process stream must finish its turn: {expected:?}"
    );

    let dir = short_data_dir("match");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    let got: Vec<String> = rt().block_on(async {
        let (mut client, _snap) = SessionClient::connect_attach(&sock, "tui-match")
            .await
            .expect("attach");
        client.prompt(prompt).expect("prompt");
        let events = collect_until_turn_finished(&mut client, 60).await;
        let _ = client.detach();
        events.iter().map(describe).collect()
    });
    stop_daemon(daemon);
    assert_eq!(
        got, expected,
        "daemon-client stream must match the in-process stream"
    );
}

/// Disconnect (detach) and re-attach: same daemon session, same
/// root thread, conversation continues.
#[test]
fn attach_reconnect_preserves_session() {
    let dir = short_data_dir("reconnect");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let (mut first, snap1) = SessionClient::connect_attach(&sock, "tui-reconnect")
            .await
            .expect("first attach");
        assert!(!snap1.root_thread_id.is_empty(), "snapshot names the root");
        first.prompt("hello before reconnect").expect("prompt 1");
        let evs = collect_until_turn_finished(&mut first, 60).await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, UiEvent::TextDelta(t) if t.contains("Scripted reply"))),
            "first turn produced a reply: {evs:?}"
        );
        first.detach().expect("detach");
        drop(first);

        // Re-attach (retry briefly: detach is applied async-side).
        let mut second = None;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match SessionClient::connect_attach(&sock, "tui-reconnect").await {
                Ok(pair) => {
                    second = Some(pair);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        let (mut second, snap2) = second.expect("re-attach after detach");
        assert_eq!(
            snap2.root_thread_id, snap1.root_thread_id,
            "reconnect must preserve the daemon session"
        );
        second.prompt("hello after reconnect").expect("prompt 2");
        let evs2 = collect_until_turn_finished(&mut second, 60).await;
        assert!(
            evs2.iter()
                .any(|e| matches!(e, UiEvent::TextDelta(t) if t.contains("hello after reconnect"))),
            "second turn on the preserved session replied: {evs2:?}"
        );
        let _ = second.detach();
    });
    stop_daemon(daemon);
}

/// Probe policy seam: missing/stale socket -> `NotRunning` (the TTY
/// path falls back in-process with a notice); a live peer answering
/// an incompatible version -> `Incompatible` (must fail, no fallback).
#[test]
fn stale_socket_falls_back_live_mismatch_fails() {
    let dir = short_data_dir("stale");
    let runtime = rt();
    // Missing socket.
    let missing = socket_path(dir.path());
    let err = runtime
        .block_on(probe_session(&missing))
        .expect_err("missing socket must not probe ok");
    assert!(
        matches!(err, ClientError::NotRunning),
        "missing socket is the fallback case, got {err:?}"
    );
    // Stale socket file: bound once, listener dropped, file remains,
    // connects are refused.
    let stale = dir.path().join("stale.sock");
    {
        let listener = StdUnixListener::bind(&stale).expect("bind stale socket");
        drop(listener);
    }
    assert!(stale.exists(), "stale socket file remains");
    let err = runtime
        .block_on(probe_session(&stale))
        .expect_err("stale socket must not probe ok");
    assert!(
        matches!(err, ClientError::NotRunning | ClientError::Connect),
        "stale socket is the fallback case, got {err:?}"
    );
    // Live but incompatible peer: must fail as incompatible.
    let live = dir.path().join("live.sock");
    spawn_mismatch_server(&live);
    let err = runtime
        .block_on(probe_session(&live))
        .expect_err("incompatible live peer must not probe ok");
    assert!(
        matches!(err, ClientError::Incompatible { daemon, ours } if daemon != ours),
        "live mismatch must be Incompatible, got {err:?}"
    );
}

/// A bound approval request travels daemon -> client with its
/// request id + bound hash; a wrong hash decides nothing; the
/// correct correlated decision allows the exact call.
#[test]
fn approval_bound_hash_roundtrip() {
    let dir = short_data_dir("approval");
    // The write tool is workspace-confined: approve a file inside
    // the daemon's workspace, not a bare tmp path.
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("daemon workspace");
    let daemon = spawn_daemon_in(
        dir.path(),
        Some(&workspace),
        &[
            ("EMBER_PERMISSION_MODE", "ask"),
            (
                "EMBER_WORKSPACE",
                workspace.to_str().expect("utf8 workspace"),
            ),
        ],
    );
    let sock = wait_for_socket(dir.path());
    let target = workspace.join("approved.txt");
    rt().block_on(async {
        let (mut client, _snap) = SessionClient::connect_attach(&sock, "tui-approval")
            .await
            .expect("attach");
        client.prompt("write file approved.txt").expect("prompt");

        // Wait for the correlated approval request on the driver stream.
        let request: ApprovalRequestView = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, client.events.recv()).await {
                    Ok(Some(SessionEvent::Approval(req))) => break req,
                    Ok(Some(_)) => continue,
                    other => panic!("expected an approval request, got {other:?}"),
                }
            }
        };
        assert!(request.bound, "request is bound: {request:?}");
        assert!(!request.request_id.is_empty(), "request id minted");
        assert!(
            !request.bound_hash.is_empty(),
            "bound hash present: {request:?}"
        );
        assert_eq!(request.tool, "write", "scripted write call: {request:?}");

        // Wrong bound hash: decides nothing (turn stays parked).
        let mut wrong = request.clone();
        wrong.bound_hash = "0".repeat(64);
        client.decide(&wrong, true).expect("send wrong decide");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !target.exists(),
            "a mismatched decision must not run the tool"
        );

        // Correct correlated decision: allow the exact call.
        client.decide(&request, true).expect("send decide");
        let events = collect_until_turn_finished(&mut client, 60).await;
        assert!(
            events.iter().any(|e| matches!(e, UiEvent::TurnFinished)),
            "turn finished after approval: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, UiEvent::ToolResult { ok: true, .. })),
            "approved tool call ran ok: {events:?}"
        );
        let _ = client.detach();
    });
    stop_daemon(daemon);
    let content = std::fs::read_to_string(&target)
        .unwrap_or_else(|e| panic!("approved write landed at {target:?}: {e}"));
    assert!(
        content.contains("updated fixture content"),
        "approved write content: {content:?}"
    );
}

/// One driver at a time: a second attach while the first holds the
/// session is rejected with `SessionBusy`, never queued silently.
#[test]
fn second_driver_rejected() {
    let dir = short_data_dir("busy");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let (mut first, _snap) = SessionClient::connect_attach(&sock, "tui-first")
            .await
            .expect("first attach");
        let err = SessionClient::connect_attach(&sock, "tui-second")
            .await
            .expect_err("second driver must be rejected");
        match err {
            ClientError::Daemon { code, .. } => assert_eq!(
                code,
                ErrorCode::SessionBusy,
                "second driver gets SessionBusy"
            ),
            other => panic!("expected Daemon(SessionBusy), got {other:?}"),
        }
        // The first driver is untouched and still owns the session.
        first.prompt("still mine").expect("first driver prompt");
        let evs = collect_until_turn_finished(&mut first, 60).await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, UiEvent::TextDelta(t) if t.contains("still mine"))),
            "first driver's turn completed: {evs:?}"
        );
        let _ = first.detach();
    });
    stop_daemon(daemon);
}

/// Regression (PR #36 QA): the explicit detach that preceded a
/// reconnect travels unscoped in the old wire shape. A stale detach
/// frame carrying a superseded attach id must never evict the live
/// driver, and the live driver's next prompt must still run.
#[test]
fn stale_detach_does_not_evict_reconnected_driver() {
    let dir = short_data_dir("stale-detach");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let (mut client, _snap) = SessionClient::connect_attach(&sock, "tui-stale")
            .await
            .expect("attach");
        client.prompt("first turn").expect("prompt");
        let evs = collect_until_turn_finished(&mut client, 60).await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, UiEvent::TextDelta(t) if t.contains("first turn"))),
            "first turn completed: {evs:?}"
        );

        // Stale detach from a superseded attach: same client id,
        // bogus attach id. Sent on a raw connection so the frame
        // lands after ownership was already established.
        let stale = RequestEnvelope::new(
            "stale-detach-frame",
            Request::SessionDetach {
                client_id: "tui-stale".to_string(),
                attach_id: Some("superseded-attach".to_string()),
            },
        );
        let line = serde_json::to_string(&stale).expect("serialise stale detach");
        let sock2 = sock.clone();
        let reply = tokio::task::spawn_blocking(move || {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let rt = rt();
            rt.block_on(async move {
                let mut stream = tokio::net::UnixStream::connect(sock2)
                    .await
                    .expect("raw connect");
                let (read, mut write) = stream.split();
                write
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .expect("write stale detach");
                let mut lines = BufReader::new(read).lines();
                lines.next_line().await.expect("read reply").expect("reply")
            })
        })
        .await
        .expect("raw detach task");
        let env: ResponseEnvelope =
            serde_json::from_str(&reply).expect("stale detach reply parses");
        assert!(
            matches!(env.body, Response::Reply { .. }),
            "stale detach reply: {env:?}"
        );

        // The live driver survived: its next prompt still runs.
        client
            .prompt("still driving")
            .expect("prompt after stale detach");
        let evs = collect_until_turn_finished(&mut client, 60).await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, UiEvent::TextDelta(t) if t.contains("still driving"))),
            "prompt after stale detach completed: {evs:?}"
        );
        let _ = client.detach();
    });
    stop_daemon(daemon);
}

/// `--once` and the non-TTY REPL never probe/attach: even with a
/// live incompatible socket at the daemon path they run their
/// current in-process construction and byte paths.
#[test]
fn once_and_repl_ignore_daemon_socket() {
    let dir = short_data_dir("ignore");
    // Incompatible live peer squatting on the control-socket path.
    spawn_mismatch_server(&socket_path(dir.path()));

    let once = Command::new(ember_bin())
        .args(["--fake", "--once", "hello ignoring daemon"])
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run ember --once");
    assert!(
        once.status.success(),
        "--once must ignore the daemon socket; stderr: {}",
        String::from_utf8_lossy(&once.stderr)
    );
    let stdout = String::from_utf8_lossy(&once.stdout);
    assert!(
        stdout.contains("Scripted reply to: hello ignoring daemon"),
        "--once byte path unchanged, stdout: {stdout}"
    );

    // Non-TTY REPL (piped stdin): same data dir, same squatted socket.
    let mut repl = Command::new(ember_bin())
        .env("EMBER_DATA_DIR", dir.path())
        .env("EMBER_DB", dir.path().join("ember.db"))
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_PERMISSION_MODE", "deny")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ember repl");
    {
        let mut stdin = repl.stdin.take().expect("repl stdin");
        stdin
            .write_all(b"hello repl ignoring daemon\n/exit\n")
            .expect("write repl input");
    }
    let out = wait_exit(repl, Duration::from_secs(60));
    assert!(
        out.status.success(),
        "non-TTY REPL must ignore the daemon socket; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Scripted reply to: hello repl ignoring daemon"),
        "REPL turn ran in-process, stdout: {stdout}"
    );
}
