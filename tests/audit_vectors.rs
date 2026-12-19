//! Pin the approval log format independently of the production hash helpers.
//! Expected values were computed offline with Python using FNV-1a 64 over
//! UTF-8 fields joined by single NUL bytes, including empty fields.

use ember::approver::{args_hash, bound_args_hash};

#[test]
fn audit_hash_wire_vectors() {
    for (tool, summary, expected) in [
        ("write", "{}", "95ee88b4e3e8e4c0"),
        ("", "", "af63bd4c8601b7df"),
        ("write", "", "2a5cbe7228ad5634"),
        ("écrire", "雪🌲", "0e119ec8e20d9f0f"),
    ] {
        assert_eq!(args_hash(tool, summary), expected, "{tool:?} {summary:?}");
    }
}

#[test]
fn bound_audit_hash_wire_vectors() {
    for (tool, summary, thread, call, expected) in [
        ("write", "{}", "thread", "call", "7f6686cbf5352070"),
        ("", "", "", "", "d94d12186c0f2fb7"),
        ("write", "", "", "c", "c34cc35ec03bfb75"),
        ("écrire", "雪🌲", "α", "🤖", "a16a8f91a782a2ff"),
    ] {
        assert_eq!(
            bound_args_hash(tool, summary, thread, call),
            expected,
            "{tool:?} {summary:?} {thread:?} {call:?}"
        );
    }
}
