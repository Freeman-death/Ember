//! P4 M1 / T7 parity: the event-extraction refactor must not change a
//! single byte of the scripted `--fake --once` tool turn on stdout or
//! stderr. Golden fixtures under `tests/parity/` were captured from the
//! pre-refactor binary (base 5aacb4d) for:
//!   ember --fake --once "read file hello.txt"
//! with a temp workspace containing only `hello.txt` ("hello world\n").
//!
//! The `[turn] …` stderr line is printed by `main.rs::print_stats`, not
//! by the turn driver; it is part of the golden because T7 covers the
//! whole process output.

use ember::tui::events::{UiEvent, UsageExtra};
use ember::tui::plain_sink::PlainSink;
use ember::tui::UiSink;
use std::io::Write;
use std::process::Command;
use std::time::Duration;

const GOLDEN_STDOUT: &str = include_str!("parity/fake-read-tool.stdout.txt");
const GOLDEN_STDERR: &str = include_str!("parity/fake-read-tool.stderr.txt");

#[test]
fn fake_once_tool_turn_matches_golden_stdout_and_stderr() {
    let workspace = tempfile::tempdir().expect("workspace tempdir");
    let data = tempfile::tempdir().expect("data tempdir");
    let user_skills = tempfile::tempdir().expect("user skills tempdir");
    std::fs::write(workspace.path().join("hello.txt"), "hello world\n").expect("seed hello.txt");

    let output = Command::new(env!("CARGO_BIN_EXE_ember"))
        .args(["--fake", "--once", "read file hello.txt"])
        .env("EMBER_DATA_DIR", data.path())
        .env("EMBER_WORKSPACE", workspace.path())
        .env("EMBER_USER_SKILLS_DIR", user_skills.path())
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("EMBER_MODEL")
        .output()
        .expect("spawn ember --fake --once");

    assert!(
        output.status.success(),
        "ember --fake --once should exit 0, got {:?}; stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).expect("stdout is utf8"),
        GOLDEN_STDOUT,
        "stdout drifted from the pre-refactor golden"
    );
    assert_eq!(
        String::from_utf8(output.stderr).expect("stderr is utf8"),
        GOLDEN_STDERR,
        "stderr drifted from the pre-refactor golden"
    );
}

/// Sink-level parity: replaying the event sequence `drive_turn` emits for
/// the same scripted turn through `PlainSink` over in-memory writers must
/// render the same bytes as the old inline `print!`/`eprintln!` calls
/// (minus main's `[turn]` stats line, which is not the sink's job).
#[test]
fn plain_sink_replays_fake_tool_turn_byte_for_byte() {
    let mut sink = PlainSink::new(Vec::new(), Vec::new());
    sink.emit(UiEvent::ToolCall {
        name: "read".to_string(),
        summary: "{\"path\":\"hello.txt\"}".to_string(),
    });
    sink.emit(UiEvent::ToolResult {
        name: "read".to_string(),
        summary: "[Text(\"1|hello world\")]".to_string(),
        ok: true,
    });
    sink.emit(UiEvent::TextDelta(
        "Scripted continuation after tool result: 1|hello world".to_string(),
    ));
    sink.emit(UiEvent::RoundFinished {
        usage: Some(UsageExtra {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            cached_input_tokens: 0,
        }),
        ttft: Duration::ZERO,
        stream: Duration::ZERO,
    });
    sink.emit(UiEvent::TurnFinished);
    let (stdout, stderr) = sink.into_writer_pair();

    assert_eq!(String::from_utf8(stdout).unwrap(), GOLDEN_STDOUT);
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        GOLDEN_STDERR.replace("[turn] rounds=1 usage(input=10, output=5, total=15)\n", "")
    );
}

/// Every legacy stderr/stdout line shape has exactly one rendering, and
/// thinking/round metrics are silent on the plain sink.
#[test]
fn plain_sink_renders_each_legacy_line_shape_and_discards_thinking() {
    let mut sink = PlainSink::new(Vec::new(), Vec::new());
    sink.emit(UiEvent::ThinkingDelta("secret reasoning".to_string()));
    sink.emit(UiEvent::Notice("warming up".to_string()));
    sink.emit(UiEvent::SubscriptionNotice {
        name: "job-7".to_string(),
        text: "done".to_string(),
    });
    sink.emit(UiEvent::CompactionApplied);
    sink.emit(UiEvent::UserChoiceRequired {
        prompt: "pick one".to_string(),
    });
    sink.emit(UiEvent::OAuthRequired {
        url: "https://example.invalid/auth".to_string(),
    });
    sink.emit(UiEvent::TextDelta("hi".to_string()));
    sink.emit(UiEvent::TurnFinished);
    let _ = sink.stdout_writer().flush();
    let (stdout, stderr) = sink.into_writer_pair();

    assert_eq!(String::from_utf8(stdout).unwrap(), "hi\n");
    assert_eq!(
        String::from_utf8(stderr).unwrap(),
        "[info] warming up\n\
         [event:job-7] done\n\
         [history compacted]\n\
         [user choice needed] pick one (v1 CLI cannot answer RAP choices yet)\n\
         [oauth required] https://example.invalid/auth\n"
    );
}

#[test]
fn plain_sink_displays_only_read_local_arguments() {
    use ember::safety::{metadata, Class, BUILTINS, TOOL_NAMES};
    for &name in TOOL_NAMES
        .iter()
        .chain(BUILTINS)
        .chain(&["complete_node", "unknown"])
    {
        let mut sink = PlainSink::new(Vec::new(), Vec::new());
        sink.emit(UiEvent::ToolCall {
            name: name.to_owned(),
            summary: "private-marker".to_owned(),
        });
        let (stdout, stderr) = sink.into_writer_pair();
        assert!(stdout.is_empty());
        let expected = match metadata(name) {
            Some((Class::ReadLocal, _)) => "private-marker",
            _ => "[redacted]",
        };
        assert_eq!(stderr, format!("\n[tool] {name} {expected}\n").as_bytes());
    }
}
