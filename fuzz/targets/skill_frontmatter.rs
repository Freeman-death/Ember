#![no_main]
//! Fuzz target (T00 Q10): skill frontmatter parsing must never
//! panic on arbitrary input.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = ember::skills::split_skill_frontmatter(&text);
});
