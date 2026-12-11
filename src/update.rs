//! `ember update` — self-update from GitHub releases.
//!
//! Design (see card t_102c6c4d for the recorded decisions):
//! - HTTP uses the existing `reqwest` 0.12 dep (rustls) — no new HTTP crate.
//! - SHA-256 via `sha2`, tar.gz via `tar` + `flate2` (pure-Rust `rust_backend`);
//!   both were absent from the lockfile and are required for checksum verify
//!   and extraction. Hand-rolled crypto / gzip was rejected.
//! - The sync core ([`plan_update`], [`install_downloaded`],
//!   [`execute_update_with_downloader`]) takes injected downloads/smoke checks,
//!   so tests never touch the network. [`run_update_cli`] is the thin async
//!   reqwest shell used by the real CLI.
//! - Extraction writes nothing until every tar entry is validated; only a
//!   regular file named exactly `ember` is extracted (`README.md`, shipped in
//!   every release tarball, is skipped; everything else rejects the update).
//! - Install is atomic via `<exe>.update.tmp` + rename, keeping the previous
//!   binary at `<exe>.bak`; failures before the rename leave the running exe
//!   byte-identical, and a failed post-install smoke check restores `.bak`.

#[cfg(test)]
use std::cmp::Ordering;
#[cfg(test)]
use std::path::{Path, PathBuf};

mod checksum;
mod execute;
mod extract;
mod install;
mod plan;
mod release;
mod run;
mod version;

pub use checksum::{parse_sha256_file, sha256_hex};
pub use execute::{execute_update_with_downloader, Action, ExecuteParams, UpdateOutcome};
pub use extract::extract_ember;
pub use install::{install_downloaded, install_new_binary, sibling_with_suffix};
pub use plan::{decide, plan_update, refusal_message, Decision, UpdatePlan};
pub use release::{platform_target, select_assets, Release, ReleaseAsset, SelectedAssets};
pub use run::{run_update_cli, smoke_check};
pub use version::{compare_versions, parse_version_tag, Version};

pub const RELEASE_LATEST_URL: &str =
    "https://api.github.com/repos/Freeman-death/Ember/releases/latest";
pub const REPO_SLUG: &str = "Freeman-death/Ember";

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
