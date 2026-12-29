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
use ember::daemon::client::{
    probe_session, ClientError, ControlClient, SessionClient, SessionEvent,
};
use ember::daemon::protocol::{
    ApprovalRequestView, EffectWire, ErrorCode, Request, RequestEnvelope, Response,
    ResponseEnvelope, UiEventWire, PROTOCOL_VERSION,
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
    // bind creates the path before listen accepts the first client.
    wait_until("control socket", Duration::from_secs(60), || {
        std::os::unix::net::UnixStream::connect(&path).is_ok()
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
/// Ignore snapshot and approval frames, but reject a failed turn immediately.
async fn collect_until_turn_finished(
    client: &mut SessionClient,
    timeout_secs: u64,
) -> Vec<UiEvent> {
    collect_success(&mut client.events, timeout_secs)
        .await
        .unwrap()
}

async fn collect_success(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
    timeout_secs: u64,
) -> Result<Vec<UiEvent>, &'static str> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(SessionEvent::Ui(UiEvent::TurnCancelled))) => return Err("turn cancelled"),
            Ok(Some(SessionEvent::Ui(UiEvent::TurnFailed(_)))) => return Err("turn failed"),
            // Approval tests deliberately reject a mismatched decision mid-turn.
            Ok(Some(SessionEvent::Error {
                command: ember::daemon::client::SessionCommandKind::Prompt,
                ..
            })) => return Err("daemon rejected prompt"),
            Ok(Some(SessionEvent::Ui(ev))) => {
                let done = matches!(ev, UiEvent::TurnFinished);
                out.push(ev);
                if done {
                    return Ok(out);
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
        UiEvent::ProfilesUnavailable => "ProfilesUnavailable".into(),
        UiEvent::Profiles { ids, active } => format!("Profiles({ids:?}, {active})"),
        UiEvent::SessionHistory(messages) => format!("SessionHistory({messages:?})"),
        UiEvent::TurnFailed(message) => format!("TurnFailed({message})"),
        UiEvent::TurnCancelled => "TurnCancelled".into(),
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

async fn raw_reply(raw: &mut ControlClient, id: &str) -> ResponseEnvelope {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let frame = tokio::time::timeout(remaining, raw.read_frame())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for raw reply {id}"))
            .expect("raw reply frame");
        if frame.id == id && matches!(frame.body, Response::Reply { .. } | Response::Error { .. }) {
            return frame;
        }
    }
}

async fn raw_command(raw: &mut ControlClient, env: RequestEnvelope) -> ResponseEnvelope {
    let id = env.id.clone();
    raw.send(&env).await.expect("send raw command");
    raw_reply(raw, &id).await
}

async fn raw_attach(sock: &Path, client_id: &str, attach_id: &str) -> ControlClient {
    let mut raw = ControlClient::connect(sock).await.expect("raw connect");
    let reply = raw_command(
        &mut raw,
        RequestEnvelope::new(
            attach_id,
            Request::SessionAttach {
                client_id: client_id.to_string(),
            },
        ),
    )
    .await;
    assert!(
        matches!(reply.body, Response::Reply { .. }),
        "raw attach {attach_id} failed: {reply:?}"
    );
    raw
}

fn assert_raw_error(frame: &ResponseEnvelope, id: &str, code: ErrorCode) {
    assert_eq!(frame.id, id, "error correlation: {frame:?}");
    match frame.body {
        Response::Error { code: got, .. } => assert_eq!(got, code, "{frame:?}"),
        _ => panic!("expected {code:?} for {id}, got {frame:?}"),
    }
}

fn detached_outcome(frame: &ResponseEnvelope) -> bool {
    match &frame.body {
        Response::Reply { result } => result["detached"]
            .as_bool()
            .unwrap_or_else(|| panic!("detach reply has no detached boolean: {frame:?}")),
        _ => panic!("detach did not reply: {frame:?}"),
    }
}

async fn raw_prompt_completes(raw: &mut ControlClient, id: &str, client_id: &str, attach_id: &str) {
    raw.send(&RequestEnvelope::new(
        id,
        Request::SessionPrompt {
            client_id: client_id.to_string(),
            attach_id: Some(attach_id.to_string()),
            prompt: format!("prompt {id}"),
        },
    ))
    .await
    .expect("raw prompt");
    let mut accepted = false;
    let mut finished = false;
    while !accepted || !finished {
        let frame = tokio::time::timeout(Duration::from_secs(20), raw.read_frame())
            .await
            .expect("raw prompt timeout")
            .expect("raw prompt frame");
        match frame.body {
            Response::Reply { .. } if frame.id == id => accepted = true,
            Response::Ui {
                event: UiEventWire::TurnFinished,
            } => finished = true,
            Response::Error { code, message } => {
                panic!("raw prompt {id} failed: {code:?}: {message}")
            }
            _ => {}
        }
    }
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
        UiEvent::SessionHistory(vec![ember::tui::HistoryMessage {
            is_user: true,
            text: "Saved prompt".into(),
        }]),
        UiEvent::TurnFailed("Check connectivity, then retry.".into()),
        UiEvent::TurnCancelled,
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

#[test]
fn idle_interrupt_does_not_cancel_next_prompt() {
    let dir = short_data_dir("idle");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    let terminal = rt().block_on(async {
        let (mut client, snapshot) = SessionClient::connect_attach(&sock, "idle")
            .await
            .expect("attach");
        assert!(!snapshot.turn_active);
        client.interrupt().expect("late interrupt");
        client.prompt("fresh turn").expect("prompt");
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(event) = client.events.recv().await {
                if let SessionEvent::Ui(
                    outcome @ (UiEvent::TurnFinished
                    | UiEvent::TurnFailed(_)
                    | UiEvent::TurnCancelled),
                ) = event
                {
                    return Some(outcome);
                }
            }
            None
        })
        .await
    });
    stop_daemon(daemon);
    assert!(
        matches!(terminal, Ok(Some(UiEvent::TurnFinished))),
        "{terminal:?}"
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

const STALE_SOCKET_FIXTURE_ENV: &str = "EMBER_TEST_STALE_SOCKET_PATH";

#[test]
#[ignore = "subprocess fixture for the stale socket probe"]
fn stale_socket_fixture_child() {
    let path = std::env::var_os(STALE_SOCKET_FIXTURE_ENV).expect("stale socket fixture path");
    let listener = StdUnixListener::bind(path).expect("bind stale socket");
    drop(listener);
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
    // A subprocess may inherit the listener while this process is running
    // other tests. Wait for the fixture process to exit before probing.
    let fixture = Command::new(std::env::current_exe().expect("find test executable"))
        .args(["--ignored", "--exact", "stale_socket_fixture_child"])
        .env(STALE_SOCKET_FIXTURE_ENV, &stale)
        .output()
        .expect("run stale socket fixture");
    assert!(
        fixture.status.success(),
        "stale socket fixture exited with {}\nstdout:\n{}\nstderr:\n{}",
        fixture.status,
        String::from_utf8_lossy(&fixture.stdout),
        String::from_utf8_lossy(&fixture.stderr)
    );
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

/// A second prompt pipelined behind an approval must not prevent the
/// connection from reading the decision that releases the engine thread.
#[test]
fn pipelined_prompt_during_approval_completes_both_turns() {
    let dir = short_data_dir("approval-pipeline");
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
    rt().block_on(async {
        let mut raw = ControlClient::connect(&sock).await.expect("raw connect");
        raw.send(&RequestEnvelope::new(
            "pipeline-attach",
            Request::SessionAttach {
                client_id: "tui-pipeline".to_string(),
            },
        ))
        .await
        .expect("attach");
        let attach = tokio::time::timeout(Duration::from_secs(10), raw.read_frame())
            .await
            .expect("attach reply timeout")
            .expect("attach reply");
        assert!(matches!(attach.body, Response::Reply { .. }), "{attach:?}");

        raw.send(&RequestEnvelope::new(
            "pipeline-prompt-1",
            Request::SessionPrompt {
                client_id: "tui-pipeline".to_string(),
                attach_id: Some("pipeline-attach".to_string()),
                prompt: "write file pipelined.txt".to_string(),
            },
        ))
        .await
        .expect("first prompt");
        let request = loop {
            let frame = tokio::time::timeout(Duration::from_secs(20), raw.read_frame())
                .await
                .expect("approval request timeout")
                .expect("approval request frame");
            match frame.body {
                Response::ApprovalRequest { request } => break request,
                Response::Error { code, message } => {
                    panic!("first prompt failed before approval: {code:?}: {message}")
                }
                _ => {}
            }
        };

        // Do not wait for prompt 2's acknowledgement: the decision is
        // immediately behind it on the same sequential connection.
        raw.send(&RequestEnvelope::new(
            "pipeline-prompt-2",
            Request::SessionPrompt {
                client_id: "tui-pipeline".to_string(),
                attach_id: Some("pipeline-attach".to_string()),
                prompt: "hello queued behind approval".to_string(),
            },
        ))
        .await
        .expect("pipeline second prompt");
        raw.send(&RequestEnvelope::new(
            "pipeline-decide",
            Request::ApprovalDecide {
                client_id: "tui-pipeline".to_string(),
                attach_id: Some("pipeline-attach".to_string()),
                request_id: request.request_id,
                bound_hash: request.bound_hash,
                allow: true,
            },
        ))
        .await
        .expect("pipeline approval decision");

        let mut finished = 0;
        let mut decided = false;
        let mut second_accepted = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while finished < 2 || !decided || !second_accepted {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = tokio::time::timeout(remaining, raw.read_frame())
                .await
                .expect("pipelined turns/decision timed out")
                .expect("pipelined response frame");
            match frame.body {
                Response::Reply { .. } if frame.id == "pipeline-prompt-2" => {
                    second_accepted = true;
                }
                Response::Reply { .. } if frame.id == "pipeline-decide" => decided = true,
                Response::Ui {
                    event: UiEventWire::TurnFinished,
                } => finished += 1,
                Response::Error { code, message } => {
                    panic!("pipelined command failed: {} {code:?}: {message}", frame.id)
                }
                _ => {}
            }
        }
    });
    stop_daemon(daemon);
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

/// A superseded connection cannot operate a newer attachment that
/// reused its client id, including through Quit or disconnect cleanup.
#[test]
fn stale_attach_frames_cannot_control_new_driver() {
    let dir = short_data_dir("stale-frames");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut stale = raw_attach(&sock, "tui-stale-frames", "stale-a1").await;
        let mut live = raw_attach(&sock, "tui-stale-frames", "live-a2").await;

        let requests = [
            Request::SessionPrompt {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("stale-a1".to_string()),
                prompt: "stale prompt must not run".to_string(),
            },
            Request::SessionInterrupt {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("stale-a1".to_string()),
            },
            Request::SessionEffect {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("stale-a1".to_string()),
                effect: EffectWire::NewThread,
            },
            Request::SessionEffect {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("stale-a1".to_string()),
                effect: EffectWire::Quit,
            },
            Request::ApprovalDecide {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("stale-a1".to_string()),
                request_id: "stale-approval".to_string(),
                bound_hash: "stale-hash".to_string(),
                allow: true,
            },
        ];
        for (index, cmd) in requests.into_iter().enumerate() {
            let id = format!("stale-command-{index}");
            let reply = raw_command(&mut stale, RequestEnvelope::new(&id, cmd)).await;
            assert_raw_error(&reply, &id, ErrorCode::NotAttached);
        }

        // A missing attach id never falls back to the connection's own
        // attach for control frames (only `session.detach` has that
        // compatibility fallback), so these fail closed too.
        let missing_id = [
            Request::SessionPrompt {
                client_id: "tui-stale-frames".to_string(),
                attach_id: None,
                prompt: "unscoped prompt must not run".to_string(),
            },
            Request::SessionInterrupt {
                client_id: "tui-stale-frames".to_string(),
                attach_id: None,
            },
            Request::SessionEffect {
                client_id: "tui-stale-frames".to_string(),
                attach_id: None,
                effect: EffectWire::NewThread,
            },
            Request::ApprovalDecide {
                client_id: "tui-stale-frames".to_string(),
                attach_id: None,
                request_id: "unscoped-approval".to_string(),
                bound_hash: "unscoped-hash".to_string(),
                allow: true,
            },
        ];
        for (index, cmd) in missing_id.into_iter().enumerate() {
            let id = format!("unscoped-command-{index}");
            let reply = raw_command(&mut stale, RequestEnvelope::new(&id, cmd)).await;
            assert_raw_error(&reply, &id, ErrorCode::NotAttached);
        }

        // EOF on the superseded connection is attach-scoped too.
        drop(stale);
        live.send(&RequestEnvelope::new(
            "live-after-stale",
            Request::SessionPrompt {
                client_id: "tui-stale-frames".to_string(),
                attach_id: Some("live-a2".to_string()),
                prompt: "live attachment survives".to_string(),
            },
        ))
        .await
        .expect("live prompt");
        let mut accepted = false;
        let mut finished = false;
        while !accepted || !finished {
            let frame = tokio::time::timeout(Duration::from_secs(20), live.read_frame())
                .await
                .expect("live turn timeout")
                .expect("live frame");
            match frame.body {
                Response::Reply { .. } if frame.id == "live-after-stale" => accepted = true,
                Response::Ui {
                    event: UiEventWire::TurnFinished,
                } => finished = true,
                Response::Error { code, message } => {
                    panic!("live prompt failed: {code:?}: {message}")
                }
                _ => {}
            }
        }
    });
    stop_daemon(daemon);
}

/// The real reconnect sequence: a stale detach is already in flight
/// when the same client id re-attaches; it must report no release and
/// leave the new attach driving.
#[test]
fn stale_detach_in_flight_does_not_evict_reconnected_attach() {
    let dir = short_data_dir("stale-detach-flight");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let stale_stream = tokio::net::UnixStream::connect(&sock)
            .await
            .expect("stale connect");
        let (read, mut write) = stale_stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let attach = ember::daemon::protocol::to_line(&RequestEnvelope::new(
            "flight-a1",
            Request::SessionAttach {
                client_id: "tui-flight".to_string(),
            },
        ))
        .expect("encode attach");
        write
            .write_all(attach.as_bytes())
            .await
            .expect("write attach");
        let attach_reply = lines
            .next_line()
            .await
            .expect("attach read")
            .expect("attach line");
        assert!(
            attach_reply.contains(r#""kind":"reply""#),
            "stale attach reply: {attach_reply}"
        );

        // Queue a partial stale-detach frame on A1, attach A2, then
        // deliver the terminating newline so the stale frame is
        // processed only after A2 owns the session.
        let detach = ember::daemon::protocol::to_line(&RequestEnvelope::new(
            "flight-stale-detach",
            Request::SessionDetach {
                client_id: "tui-flight".to_string(),
                attach_id: Some("flight-a1".to_string()),
            },
        ))
        .expect("encode detach");
        let (body, newline) = detach.as_bytes().split_at(detach.len() - 1);
        write
            .write_all(body)
            .await
            .expect("queue stale detach body");
        write.flush().await.expect("flush stale detach body");

        let mut live = raw_attach(&sock, "tui-flight", "flight-a2").await;
        write
            .write_all(newline)
            .await
            .expect("deliver stale detach");
        write.flush().await.expect("flush stale detach");
        let reply = lines
            .next_line()
            .await
            .expect("stale detach read")
            .expect("stale detach line");
        let reply: ResponseEnvelope = serde_json::from_str(&reply).expect("stale detach parses");
        assert!(
            !detached_outcome(&reply),
            "stale detach must report that it released nothing: {reply:?}"
        );
        raw_prompt_completes(&mut live, "flight-live-prompt", "tui-flight", "flight-a2").await;
    });
    stop_daemon(daemon);
}

/// Missing detach ids only use the same connection's attach, and a
/// successful explicit detach reports true and aborts that attachment.
#[test]
fn detach_outcome_missing_id_and_same_connection_fallback() {
    let dir = short_data_dir("detach-outcome");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut live = raw_attach(&sock, "tui-outcome", "outcome-a1").await;
        let mut fresh = ControlClient::connect(&sock)
            .await
            .expect("fresh raw connect");
        let reply = raw_command(
            &mut fresh,
            RequestEnvelope::new(
                "fresh-missing-detach",
                Request::SessionDetach {
                    client_id: "tui-outcome".to_string(),
                    attach_id: None,
                },
            ),
        )
        .await;
        assert!(
            !detached_outcome(&reply),
            "a fresh connection with no attach cannot clear: {reply:?}"
        );
        raw_prompt_completes(&mut live, "before-same-detach", "tui-outcome", "outcome-a1").await;

        let reply = raw_command(
            &mut live,
            RequestEnvelope::new(
                "same-missing-detach",
                Request::SessionDetach {
                    client_id: "tui-outcome".to_string(),
                    attach_id: None,
                },
            ),
        )
        .await;
        assert!(
            detached_outcome(&reply),
            "same-connection fallback releases its attach: {reply:?}"
        );
        let rejected = raw_command(
            &mut live,
            RequestEnvelope::new(
                "after-detach-prompt",
                Request::SessionPrompt {
                    client_id: "tui-outcome".to_string(),
                    attach_id: Some("outcome-a1".to_string()),
                    prompt: "must not run after detach".to_string(),
                },
            ),
        )
        .await;
        assert_raw_error(&rejected, "after-detach-prompt", ErrorCode::NotAttached);
    });
    stop_daemon(daemon);
}

/// A detach that lands while the forwarder still has frames queued must
/// not damage the wire. Regression for a forwarder cancelled mid-frame:
/// the truncated snapshot left no newline, so the next frame was appended
/// to it and the client read an unparseable line (`Protocol`) for every
/// reply after that. Now the forwarder is stopped between frames and its
/// gated write re-checks the stop flag under the connection lock, so the
/// stream always ends on a frame boundary and no forwarded frame may
/// follow the detach acknowledgement.
#[test]
fn detach_ack_leaves_the_wire_on_a_frame_boundary() {
    let dir = short_data_dir("detach-boundary");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut live = raw_attach(&sock, "tui-boundary", "boundary-a1").await;
        // Prove forwarding works before the race is set up.
        raw_prompt_completes(&mut live, "boundary-warmup", "tui-boundary", "boundary-a1").await;
        // Start a turn and then detach while its frames are still on the
        // wire, with more work queued behind them: the forwarder must be
        // publishing exactly when the detach is handled.
        live.send(&RequestEnvelope::new(
            "boundary-live",
            Request::SessionPrompt {
                client_id: "tui-boundary".to_string(),
                attach_id: Some("boundary-a1".to_string()),
                prompt: "boundary live turn".to_string(),
            },
        ))
        .await
        .expect("send live prompt");
        let mut forwarded = 0usize;
        let seen = tokio::time::Instant::now() + Duration::from_secs(60);
        while forwarded == 0 {
            let remaining = seen.saturating_duration_since(tokio::time::Instant::now());
            let frame = tokio::time::timeout(remaining, live.read_frame())
                .await
                .expect("timed out waiting for the live turn to start forwarding")
                .expect("every frame on the wire must stay readable");
            if matches!(frame.body, Response::Ui { .. } | Response::Snapshot { .. }) {
                forwarded += 1;
            }
        }
        for i in 0..4 {
            live.send(&RequestEnvelope::new(
                format!("boundary-{i}"),
                Request::SessionPrompt {
                    client_id: "tui-boundary".to_string(),
                    attach_id: Some("boundary-a1".to_string()),
                    prompt: format!("boundary prompt {i}"),
                },
            ))
            .await
            .expect("pipeline prompt");
        }
        live.send(&RequestEnvelope::new(
            "boundary-detach",
            Request::SessionDetach {
                client_id: "tui-boundary".to_string(),
                attach_id: Some("boundary-a1".to_string()),
            },
        ))
        .await
        .expect("pipeline detach");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let ack = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let frame = tokio::time::timeout(remaining, live.read_frame())
                .await
                .expect("timed out waiting for the detach acknowledgement")
                .expect("every frame on the wire must stay readable");
            if matches!(frame.body, Response::Ui { .. } | Response::Snapshot { .. }) {
                forwarded += 1;
            }
            if frame.id == "boundary-detach" {
                break frame;
            }
        };
        assert!(
            detached_outcome(&ack),
            "detach was not acknowledged: {ack:?}"
        );
        // Drain everything still on the wire: it may be a correlated
        // reply/error for an earlier request (those are not gated), it may
        // never be a forwarded frame, and every frame must stay readable.
        let quiet_until = tokio::time::Instant::now() + Duration::from_millis(750);
        let mut after = 0usize;
        loop {
            let remaining = quiet_until.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, live.read_frame()).await {
                Err(_elapsed) => break,
                Ok(Ok(frame)) => {
                    after += 1;
                    assert!(
                        !matches!(frame.body, Response::Ui { .. } | Response::Snapshot { .. }),
                        "forwarded frame published after the detach ack: {frame:?}"
                    );
                }
                Ok(Err(err)) => {
                    panic!("the stream became unreadable after the detach ack: {err:?}")
                }
            }
        }
        // `forwarded` counted frames published while the detach was being
        // handled. It is not asserted on: the pre-detach read above already
        // guarantees at least one, so an assertion here could never fail and
        // would not be evidence of anything.
        let _ = forwarded;
        let _ = after;
    });
    stop_daemon(daemon);
}

/// A peer that stops draining its socket must lose the connection rather
/// than keep a slot pinned forever or be handed a stream it cannot trust.
/// The write is bounded (`EMBER_WRITE_TIMEOUT_MS`), and a timed-out or
/// partial write shuts the write half down, so the client reaches a
/// terminal error instead of hanging.
#[test]
fn stalled_peer_loses_the_connection_instead_of_hanging() {
    let dir = short_data_dir("stalled-peer");
    let daemon = spawn_daemon(
        dir.path(),
        &[
            ("EMBER_PERMISSION_MODE", "deny"),
            ("EMBER_WRITE_TIMEOUT_MS", "400"),
        ],
    );
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut live = raw_attach(&sock, "tui-stalled", "stalled-a1").await;
        // Every scripted turn forwards a ~44 KiB snapshot, so 40 turns is
        // ~1.7 MiB pending: far above any default AF_UNIX send+receive buffer
        // pair (~0.4 MiB worst case), which makes the stall unavoidable
        // rather than likely.
        for i in 0..40 {
            live.send(&RequestEnvelope::new(
                format!("stalled-{i}"),
                Request::SessionPrompt {
                    client_id: "tui-stalled".to_string(),
                    attach_id: Some("stalled-a1".to_string()),
                    prompt: format!("stalled prompt {i}"),
                },
            ))
            .await
            .expect("pipeline prompt");
        }
        // Nobody drains while the daemon keeps writing.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, live.read_frame()).await {
                // Terminal: whatever was buffered is gone and the connection
                // is closed (possibly after an unparseable tail).
                Ok(Err(_)) => break,
                Ok(Ok(_buffered)) => continue,
                Err(_elapsed) => panic!("the daemon kept a stalled connection alive"),
            }
        }
    });
    stop_daemon(daemon);
}

/// A detach frame that does not release this connection's attachment
/// reports `detached: false` and must leave the live stream forwarding.
/// Stopping the forwarder on a rejected detach would silently strand a
/// driver that still owns the session.
#[test]
fn rejected_detach_keeps_the_live_forwarder() {
    let dir = short_data_dir("detach-rejected");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut live = raw_attach(&sock, "tui-rejected", "rejected-a1").await;
        raw_prompt_completes(&mut live, "rej-warmup", "tui-rejected", "rejected-a1").await;
        // Someone else naming our attach id cannot clear it.
        let reply = raw_command(
            &mut live,
            RequestEnvelope::new(
                "rej-wrong-client",
                Request::SessionDetach {
                    client_id: "another-client".to_string(),
                    attach_id: Some("rejected-a1".to_string()),
                },
            ),
        )
        .await;
        assert!(
            !detached_outcome(&reply),
            "a foreign client id must not clear this attach: {reply:?}"
        );
        // A stale attach id that was never ours is a no-op too.
        let reply = raw_command(
            &mut live,
            RequestEnvelope::new(
                "rej-stale-id",
                Request::SessionDetach {
                    client_id: "tui-rejected".to_string(),
                    attach_id: Some("not-this-attach".to_string()),
                },
            ),
        )
        .await;
        assert!(
            !detached_outcome(&reply),
            "a stale attach id must not clear this attach: {reply:?}"
        );
        // Proof the stream is still live: a whole turn has to complete,
        // including its terminal `TurnFinished`.
        raw_prompt_completes(&mut live, "rej-after", "tui-rejected", "rejected-a1").await;
    });
    stop_daemon(daemon);
}

/// Prompt rejection is explicit both on the raw wire and through the
/// shipping SessionClient event path (which must not drop errors).
#[test]
fn prompt_rejection_reaches_raw_wire_and_session_client() {
    let dir = short_data_dir("prompt-rejection");
    let daemon = spawn_daemon(dir.path(), &[("EMBER_PERMISSION_MODE", "deny")]);
    let sock = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut raw = ControlClient::connect(&sock).await.expect("raw connect");
        let reply = raw_command(
            &mut raw,
            RequestEnvelope::new(
                "non-driver-prompt",
                Request::SessionPrompt {
                    client_id: "never-attached".to_string(),
                    attach_id: Some("not-an-attach".to_string()),
                    prompt: "must be rejected".to_string(),
                },
            ),
        )
        .await;
        assert_raw_error(&reply, "non-driver-prompt", ErrorCode::NotAttached);

        let (mut stale, _) = SessionClient::connect_attach(&sock, "tui-rejected")
            .await
            .expect("stale attach");
        let (mut live, _) = SessionClient::connect_attach(&sock, "tui-rejected")
            .await
            .expect("replacement attach");
        stale.prompt("stale client prompt").expect("local send");
        let event = tokio::time::timeout(Duration::from_secs(10), stale.events.recv())
            .await
            .expect("SessionClient dropped prompt rejection")
            .expect("session event stream closed");
        match event {
            SessionEvent::Error {
                command: ember::daemon::client::SessionCommandKind::Prompt,
                code: ErrorCode::NotAttached,
                message,
            } => assert!(!message.is_empty()),
            other => panic!("expected correlated NotAttached prompt error, got {other:?}"),
        }

        live.prompt("live client still runs").expect("live prompt");
        let events = collect_until_turn_finished(&mut live, 60).await;
        assert!(events.iter().any(|e| matches!(e, UiEvent::TurnFinished)));
        let _ = live.detach();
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
        assert!(
            !detached_outcome(&env),
            "stale detach releases nothing: {env:?}"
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

#[test]
fn large_session_snapshot_round_trips_on_attach_and_after_turn() {
    let dir = short_data_dir("large-snapshot");
    let db_path = dir.path().join("ember.db");
    ember::store::Db::open(&db_path).expect("initialize schema");
    let expected: Vec<_> = (0..900)
        .map(|index| format!("historical-{index:04}-{}", "x".repeat(100)))
        .collect();
    let mut db = rusqlite::Connection::open(&db_path).expect("open fixture database");
    let tx = db.transaction().expect("begin fixture");
    for id in &expected {
        tx.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES (?1, ?1)",
            [id],
        )
        .expect("seed historical thread");
    }
    tx.commit().expect("commit fixture");
    drop(db);

    let daemon = spawn_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let result = rt().block_on(async {
        let (mut client, snapshot) = SessionClient::connect_attach(&path, "large-snapshot").await?;
        let snapshot_bytes = serde_json::to_vec(&snapshot)
            .expect("encode snapshot")
            .len();
        eprintln!("large session snapshot: {snapshot_bytes} encoded bytes");
        assert!(snapshot_bytes > 128 * 1024);
        let attached = snapshot.sessions;
        client.prompt("hello after attaching")?;
        let refreshed = tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(event) = client.events.recv().await {
                if let SessionEvent::Snapshot(snapshot) = event {
                    return Some(snapshot.sessions);
                }
            }
            None
        })
        .await;
        Ok::<_, ClientError>((attached, refreshed))
    });
    stop_daemon(daemon);

    let (attached, refreshed) = result.expect("attach with a large snapshot");
    for entries in [
        attached,
        refreshed
            .expect("snapshot timeout")
            .expect("post-turn snapshot"),
    ] {
        let actual: Vec<_> = entries
            .into_iter()
            .filter(|row| row.id.starts_with("historical-"))
            .map(|row| row.id)
            .collect();
        assert_eq!(actual, expected);
    }
}

#[test]
fn attach_reports_the_database_prompt_byte_count() {
    let dir = short_data_dir("profile-snapshot");
    let db_path = dir.path().join("ember.db");
    ember::store::Db::open(&db_path).expect("initialize schema");
    let prompt = "Résumé from the database";
    let db = rusqlite::Connection::open(&db_path).expect("open fixture database");
    let changed = db
        .execute(
            "UPDATE agent_profiles SET system_prompt=?1 WHERE profile_id=?2",
            [prompt, ember::store::DEFAULT_AGENT_PROFILE_ID],
        )
        .expect("edit the default profile");
    assert_eq!(changed, 1);
    drop(db);

    let daemon = spawn_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let result = rt().block_on(SessionClient::connect_attach(&path, "profile-snapshot"));
    stop_daemon(daemon);

    let (_, snapshot) = result.expect("attach with database prompt");
    let system_bytes = snapshot
        .context_segments
        .into_iter()
        .find_map(|(label, bytes)| (label == "System prompt").then_some(bytes));
    assert_eq!(system_bytes, Some(prompt.len()));
}

#[test]
fn daemon_snapshots_keep_the_loaded_profile_until_restart() {
    let dir = short_data_dir("profile-switch");
    let db = ember::store::Db::open(&dir.path().join("ember.db")).expect("initialize schema");
    let default_id = ember::store::DEFAULT_AGENT_PROFILE_ID;
    let old_bytes = db
        .agent_profile(default_id)
        .expect("default profile")
        .system_prompt
        .len();
    let prompt = "Profil concentré";
    rusqlite::Connection::open(dir.path().join("ember.db"))
        .expect("open fixture database")
        .execute(
            "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
             VALUES ('focused', 'Focused', ?1, 'Focused worker')",
            [prompt],
        )
        .expect("add alternate profile");

    let current_bytes = || {
        let path = wait_for_socket(dir.path());
        let (_, snapshot) = rt()
            .block_on(SessionClient::connect_attach(&path, "profile-switch"))
            .expect("attach and read snapshot");
        snapshot
            .context_segments
            .into_iter()
            .find_map(|(label, bytes)| (label == "System prompt").then_some(bytes))
    };

    let daemon = spawn_daemon(dir.path(), &[]);
    wait_for_socket(dir.path());
    db.select_agent_profile("focused")
        .expect("persist new selection");
    let before_restart = current_bytes();
    stop_daemon(daemon);

    let daemon = spawn_daemon(dir.path(), &[]);
    let after_restart = current_bytes();
    stop_daemon(daemon);

    assert_eq!(before_restart, Some(old_bytes));
    assert_eq!(after_restart, Some(prompt.len()));
}

#[test]
fn oversized_persisted_memory_fails_attach_before_snapshot_materialization() {
    let dir = short_data_dir("oversized-snapshot");
    let daemon = spawn_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    rt().block_on(async {
        let mut client = ControlClient::connect(&path).await.expect("connect");
        let init = raw_command(
            &mut client,
            RequestEnvelope::new(
                "snapshot-init",
                Request::SessionInit {
                    client_id: "oversized-snapshot".to_owned(),
                },
            ),
        )
        .await;
        let value = ember::daemon::client::reply_value(&[init]).expect("session init reply");
        let root_id = value["root_thread_id"].as_str().expect("root id");
        let db = ember::store::Db::open(&dir.path().join("ember.db")).expect("open DB");
        db.upsert_memory(root_id, root_id, "oversized", &"x".repeat(3 * 1024 * 1024))
            .expect("seed oversized persisted snapshot source");
        drop(db);

        let attach = raw_command(
            &mut client,
            RequestEnvelope::new(
                "snapshot-attach",
                Request::SessionAttach {
                    client_id: "oversized-snapshot".to_owned(),
                },
            ),
        )
        .await;
        assert_raw_error(&attach, "snapshot-attach", ErrorCode::PayloadTooLarge);
    });
    stop_daemon(daemon);
}

async fn assert_profile_turn(client: &mut SessionClient, prompt: &str) {
    let started = Instant::now();
    client.prompt(prompt).unwrap();
    let events = collect_until_turn_finished(client, 20).await;
    assert_eq!(
        events.iter().map(describe).collect::<Vec<_>>(),
        [
            format!("TextDelta(Scripted reply to: {prompt})"),
            "RoundFinished".into(),
            "TurnFinished".into()
        ],
        "profile turn {prompt} at {:?}",
        started.elapsed()
    );
}

async fn idle_snapshot(
    client: &mut SessionClient,
    root: &str,
) -> ember::daemon::protocol::SessionSnapshot {
    let Some(SessionEvent::Snapshot(snapshot)) = client.events.recv().await else {
        panic!("expected one terminal event followed by an idle snapshot");
    };
    assert_eq!(snapshot.root_thread_id, root);
    assert!(!snapshot.turn_active);
    snapshot
}

async fn switch_live_profile(path: PathBuf, prompt: &str) -> (SessionClient, String) {
    use ember::tui::Effect;
    let (mut client, initial) = SessionClient::connect_attach(&path, "profile-live")
        .await
        .unwrap();
    let root = &initial.root_thread_id;
    assert_profile_turn(&mut client, "before").await;
    // Keep ListProfiles concurrent with actor teardown. Verify the previous
    // turn's idle snapshot arrives before accepting the profile list.
    client.effect(&Effect::ListProfiles).unwrap();
    idle_snapshot(&mut client, root).await;
    let Some(SessionEvent::Ui(UiEvent::Profiles { ids, active })) = client.events.recv().await
    else {
        panic!("expected the profile list after the first idle snapshot");
    };
    assert_eq!(ids, ["default", "focused"]);
    assert_eq!(active, "default");
    client
        .effect(&Effect::SwitchProfile("focused".into()))
        .unwrap();
    assert!(matches!(
        client.events.recv().await,
        Some(SessionEvent::Ui(UiEvent::Notice(text))) if text == "Active profile: focused"
    ));
    let snapshot = idle_snapshot(&mut client, root).await;
    assert!(snapshot
        .context_segments
        .contains(&("System prompt".into(), prompt.len())));
    (client, initial.root_thread_id)
}

async fn exercise_profile_switch(path: PathBuf, prompt: &str) {
    let (mut client, root) = switch_live_profile(path, prompt).await;
    assert_profile_turn(&mut client, "after").await;
    idle_snapshot(&mut client, &root).await;
}

#[test]
fn live_profile_switch_keeps_daemon_conversation_and_refreshes_context() {
    let dir = short_data_dir("switch-live");
    let db = ember::store::Db::open(&dir.path().join("ember.db")).unwrap();
    let prompt = "Live profile é";
    db.create_agent_profile("focused", "Focused", prompt, None)
        .unwrap();
    let daemon = spawn_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let result = rt().block_on(async {
        tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(30),
                exercise_profile_switch(path, prompt),
            )
            .await
        })
        .await
    });
    stop_daemon(daemon);
    result.unwrap().unwrap();
    assert_eq!(db.selected_agent_profile_id().unwrap(), "focused");
}

#[test]
fn live_profile_switch_failed_history_commit_ends_the_turn() {
    let dir = short_data_dir("switch-fail");
    let db_path = dir.path().join("ember.db");
    let db = ember::store::Db::open(&db_path).unwrap();
    let prompt = "Live profile é";
    db.create_agent_profile("focused", "Focused", prompt, None)
        .unwrap();
    // Abort only the second assistant insert, after model output and before
    // Infinity can publish CompletionFinished. No timing or lock races.
    let conn = rusqlite::Connection::open(db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_after BEFORE INSERT ON messages WHEN NEW.ord = 3
         BEGIN SELECT RAISE(ABORT, 'private-canary'); END",
    )
    .unwrap();
    let daemon = spawn_daemon(dir.path(), &[]);
    let path = wait_for_socket(dir.path());
    let result = rt().block_on(async {
        tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                let (mut client, root) = switch_live_profile(path, prompt).await;
                client.prompt("after").unwrap();
                tokio::time::timeout(Duration::from_secs(20), async {
                    // A partial delta may have streamed before the failure
                    // signal wins the biased select over queued model events.
                    let mut event = client.events.recv().await;
                    if let Some(SessionEvent::Ui(UiEvent::TextDelta(text))) = &event {
                        assert_eq!(text, "Scripted reply to: after");
                        event = client.events.recv().await;
                    }
                    assert!(
                        matches!(&event, Some(SessionEvent::Ui(UiEvent::TurnFailed(message)))
                        if message == "Turn failed. Try again."),
                        "{event:?}"
                    );
                })
                .await
                .expect("missing terminal outcome after failed history commit");
                idle_snapshot(&mut client, &root).await;
            })
            .await
        })
        .await
    });
    stop_daemon(daemon);
    result.unwrap().unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn turn_collector_does_not_credit_a_later_success_to_a_failed_prompt() {
    use ember::daemon::client::SessionCommandKind;
    let errors = [
        (SessionEvent::Ui(UiEvent::TurnCancelled), "turn cancelled"),
        (
            SessionEvent::Ui(UiEvent::TurnFailed("fixture".into())),
            "turn failed",
        ),
        (
            SessionEvent::Error {
                command: SessionCommandKind::Prompt,
                code: ErrorCode::NotAttached,
                message: "fixture".into(),
            },
            "daemon rejected prompt",
        ),
    ];
    rt().block_on(async {
        for (error, expected) in errors {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(SessionEvent::Ui(UiEvent::TextDelta("after".into())))
                .unwrap();
            tx.send(error).unwrap();
            tx.send(SessionEvent::Ui(UiEvent::TurnFinished)).unwrap();
            assert_eq!(collect_success(&mut rx, 20).await.unwrap_err(), expected);
            assert!(matches!(
                rx.try_recv(),
                Ok(SessionEvent::Ui(UiEvent::TurnFinished))
            ));
        }
    });
}
