use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::install::{install_downloaded, sibling_with_suffix};
use super::plan::{plan_update, refusal_message, UpdatePlan};
use super::release::SelectedAssets;
use super::{RELEASE_LATEST_URL, REPO_SLUG};

pub fn smoke_check(path: &Path, expected_version: &str) -> Result<(), String> {
    let mut cmd = Command::new(path);
    cmd.arg("--version");
    // T00 Q6: version probe needs no secrets; allowlist-only env.
    crate::sys::env::apply_allowlisted_env(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| format!("cannot run {} --version: {e}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited with {}",
            path.display(),
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.contains(expected_version) {
        return Err(format!(
            "{} --version printed '{stdout}' which does not contain expected version {expected_version}",
            path.display()
        ));
    }
    Ok(())
}

async fn fetch_bytes(client: &reqwest::Client, url: &str, what: &str) -> Result<Vec<u8>, String> {
    let resp =
        client.get(url).send().await.map_err(|e| {
            format!("failed to download {what} from {url}: {e}; nothing was changed")
        })?;
    if !resp.status().is_success() {
        return Err(format!(
            "downloading {what} from {url} returned HTTP {}; nothing was changed",
            resp.status()
        ));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("failed to read {what} from {url}: {e}; nothing was changed"))
}

/// Real `ember update` entry point. Returns a process exit code.
pub async fn run_update_cli(check: bool, force: bool) -> i32 {
    report_update(run_update(check, force).await)
}

fn report_update(result: Result<String, String>) -> i32 {
    match result {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(e) => {
            eprintln!("update failed: {e}");
            1
        }
    }
}

fn current_exe_path() -> Result<PathBuf, String> {
    let exe_raw = std::env::current_exe()
        .map_err(|e| format!("cannot locate the running ember executable: {e}"))?;
    Ok(std::fs::canonicalize(&exe_raw).unwrap_or(exe_raw))
}

fn build_http_client(current_version: &str) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(format!("ember-update/{current_version}"))
        .timeout(Duration::from_secs(120));
    // The Ember repo is private: unauthenticated calls get a bare 404. Accept
    // an optional token from the environment (never logged, never persisted).
    let token = ["EMBER_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()));
    if let Some(token) = token {
        let mut headers = reqwest::header::HeaderMap::new();
        let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|_| {
                "configured GitHub token is not a valid Authorization header value".to_string()
            })?;
        headers.insert(reqwest::header::AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }
    builder
        .build()
        .map_err(|e| format!("cannot build HTTP client: {e}"))
}

#[cfg(all(
    test,
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )
))]
#[path = "http_tests.rs"]
mod http_tests;

#[cfg(test)]
fn test_latest_url() -> String {
    match std::env::var("EMBER_TEST_API_BASE") {
        Ok(base) => format!(
            "{}/repos/{REPO_SLUG}/releases/latest",
            base.trim_end_matches('/')
        ),
        Err(_) => RELEASE_LATEST_URL.into(),
    }
}

async fn fetch_latest_release_json(client: &reqwest::Client) -> Result<String, String> {
    #[cfg(test)]
    let url = test_latest_url();
    #[cfg(not(test))]
    let url = RELEASE_LATEST_URL;
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| {
            format!("failed to query the latest ember release from GitHub ({e}); check your network connection — nothing was changed")
        })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(if status == reqwest::StatusCode::NOT_FOUND {
            format!(
                "GitHub release API returned HTTP 404: no latest release found — if this \
                 repository is private, set EMBER_GITHUB_TOKEN (or GITHUB_TOKEN) with access \
                 to {REPO_SLUG} and retry; nothing was changed"
            )
        } else {
            format!("GitHub release API returned HTTP {status}; nothing was changed")
        });
    }
    resp.text()
        .await
        .map_err(|e| format!("failed to read GitHub release response: {e}"))
}

fn check_plan_message(
    current: &str,
    latest: &str,
    target: &str,
    update_available: bool,
    latest_is_older: bool,
) -> String {
    if update_available {
        format!(
            "ember {current} ({target}): update available — latest release is {latest}. \
             Run `ember update` to install it."
        )
    } else if latest_is_older {
        format!(
            "ember {current}: the latest GitHub release ({latest}) is older than your \
             installed version; `ember update` would refuse a downgrade without --force."
        )
    } else {
        format!("ember {current}: up to date (latest release is also {latest}); --check downloaded and installed nothing.")
    }
}

async fn install_plan(
    client: &reqwest::Client,
    exe: &Path,
    current: String,
    latest: String,
    forced: bool,
    assets: SelectedAssets,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<String, String> {
    let checksum_text = fetch_bytes(client, &assets.checksum_url, &assets.checksum_name).await?;
    let tarball = fetch_bytes(client, &assets.tarball_url, &assets.tarball_name).await?;
    install_downloaded(
        exe,
        &latest,
        &assets.tarball_name,
        &tarball,
        &checksum_text,
        smoke,
    )?;
    let bak = sibling_with_suffix(exe, ".bak");
    Ok(format!(
        "updated ember {current} -> {latest}{}; previous binary kept at {} \
         (restore manually if needed)",
        if forced { " (--force)" } else { "" },
        bak.display()
    ))
}

async fn run_update(check: bool, force: bool) -> Result<String, String> {
    let current_version = env!("CARGO_PKG_VERSION");
    let exe = current_exe_path()?;
    run_update_at(current_version, &exe, check, force, &smoke_check).await
}

async fn run_update_at(
    current_version: &str,
    exe: &Path,
    check: bool,
    force: bool,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<String, String> {
    let client = build_http_client(current_version)?;
    let release_json = fetch_latest_release_json(&client).await?;
    let plan = plan_update(
        current_version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        &release_json,
        check,
        force,
    )?;
    match plan {
        UpdatePlan::Check {
            current,
            latest,
            target,
            update_available,
            latest_is_older,
        } => Ok(check_plan_message(
            &current,
            &latest,
            &target,
            update_available,
            latest_is_older,
        )),
        UpdatePlan::UpToDate { current, latest } => Ok(format!(
            "ember {current} is up to date (latest release {latest}); nothing to do."
        )),
        UpdatePlan::RefuseDowngrade { current, latest } => Err(refusal_message(&current, &latest)),
        UpdatePlan::Install {
            current,
            latest,
            forced,
            assets,
            ..
        } => install_plan(&client, exe, current, latest, forced, assets, smoke).await,
    }
}
