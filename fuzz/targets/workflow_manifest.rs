#![no_main]
//! Fuzz target (T00 Q10): workflow manifest JSON parsing (the
//! stored `artifact_manifest_json` shape: array of
//! {path,size,sha256}) + revision hashing must never panic.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(data) else {
        return;
    };
    let Some(arr) = value.as_array() else {
        return;
    };
    let mut entries = Vec::new();
    for e in arr {
        entries.push(ember::workflow::ManifestEntry {
            path: e
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            size: e.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
            sha256: e
                .get("sha256")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    let _ = ember::workflow::revision_hash(&entries);
});
