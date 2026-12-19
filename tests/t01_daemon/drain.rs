use super::*;
use ember::daemon::{client, protocol::Request};

// Keep the slow handler in flight until the test has observed daemon.signal.
pub(super) async fn wait_if_gated() {
    if let Some(path) = std::env::var_os("T01_DRAIN_GATE") {
        let path = PathBuf::from(path);
        tokio::time::timeout(Duration::from_secs(15), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("test gate never released");
    }
}

fn gated_handler(path: &Path, delay: &str) -> Child {
    enqueue(path, "test.slice4", "{}", "gated");
    let mut cmd = child_command(path, "slow", "30");
    cmd.env("EMBER_DAEMON_DRAIN_SECS", "1")
        .env("T01_DAEMON_CHILD_SLEEP_MS", delay)
        .env("T01_DRAIN_GATE", path.join("release"));
    let child = spawn(&mut cmd);
    wait_until_with_db(path, "started", Duration::from_secs(60), |db| {
        db.get_daemon_state("handler.runs:gated").unwrap().is_some()
    });
    child
}

fn interrupt(child: &Child) {
    assert!(Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .status()
        .unwrap()
        .success());
}

fn late_shutdown(signal: &str) {
    let dir = short_data_dir("late");
    let path = dir.path();
    let child = gated_handler(path, "100");
    // Deliberately exceed the entire configured budget before the request.
    std::thread::sleep(Duration::from_millis(1100));
    match signal {
        "SIGTERM" => send_sigterm(&child),
        "SIGINT" => interrupt(&child),
        "control.shutdown" => {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(client::run_command(
                    &path.join("ember.sock"),
                    "stop",
                    Request::Shutdown,
                ))
                .unwrap();
        }
        _ => unreachable!(),
    }
    wait_for_log(path, signal, Duration::from_secs(5));
    std::fs::write(path.join("release"), []).unwrap();
    let output = wait_exit(child, Duration::from_secs(10));
    assert!(
        output.status.success(),
        "late {signal}: {:?}",
        output.status
    );
    assert_eq!(
        open_db(path).get_event(1).unwrap().unwrap().status,
        EVENT_STATUS_DONE
    );
    assert!(read_logs(path).contains("daemon.drain.done"));
}

#[test]
fn late_sigterm() {
    late_shutdown("SIGTERM");
}
#[test]
fn late_sigint() {
    late_shutdown("SIGINT");
}
#[test]
fn late_control() {
    late_shutdown("control.shutdown");
}

#[test]
fn second_signal_cannot_restart_budget() {
    let dir = short_data_dir("repeat");
    let path = dir.path();
    let child = gated_handler(path, "700");
    send_sigterm(&child);
    wait_for_log(path, "SIGTERM", Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(600));
    interrupt(&child);
    std::fs::write(path.join("release"), []).unwrap();
    let output = wait_exit(child, Duration::from_secs(10));
    assert_eq!(output.status.code(), Some(10));
    assert_eq!(
        open_db(path).get_event(1).unwrap().unwrap().status,
        EVENT_STATUS_CLAIMED
    );
    assert_eq!(read_logs(path).matches("daemon.signal").count(), 1);
}
