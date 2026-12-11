//! T00 Q9: secrets must not appear in user/model-visible errors.
//! `ember --doctor` reports only the key length, and provider
//! transport errors must not echo the Authorization key.

use std::process::Command;

const SENTINEL: &str = "sk-Q9-SENTINEL-do-not-print-0123456789";

#[test]
fn doctor_does_not_print_api_key() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).expect("ws");
    let out = Command::new(env!("CARGO_BIN_EXE_ember"))
        .arg("--doctor")
        .current_dir(&ws)
        .env("OPENROUTER_API_KEY", SENTINEL)
        .env("EMBER_FAKE_MODEL", "1")
        .env("EMBER_DATA_DIR", dir.path().join("data"))
        .env("EMBER_WORKSPACE", &ws)
        .output()
        .expect("run doctor");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Ember doctor"),
        "doctor output:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("openrouter_key: present (len="),
        "doctor should report presence+length only:\n{stdout}"
    );
    assert!(
        !stdout.contains(SENTINEL),
        "doctor leaked key in stdout:\n{stdout}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "doctor leaked key in stderr:\n{stderr}"
    );
}

#[test]
fn provider_transport_error_does_not_print_api_key() {
    use ember::provider::openrouter::OpenRouterProvider;
    use infinity_provider_protocol::ModelProvider as _;

    // Bind then drop to obtain a refused loopback port.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);

    let provider =
        OpenRouterProvider::with_base_url(Some(SENTINEL.to_string()), &format!("http://{addr}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let result = runtime.block_on(async { provider.list_models().await });
    let err = result.expect_err("closed port must error");
    let shown = format!("{err} {err:?}");
    assert!(
        !shown.contains(SENTINEL),
        "provider error must not contain the api key: {shown}"
    );
}
