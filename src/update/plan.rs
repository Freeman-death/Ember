use std::cmp::Ordering;

use super::release::{platform_target, select_assets, Release, SelectedAssets};
use super::version::{compare_versions, parse_version_tag, Version};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    CheckOnly,
    UpToDate,
    InstallNewer,
    InstallForced,
    RefuseDowngrade,
}

/// --check wins over --force. Without --force an older latest is a refused
/// downgrade; with --force, equal (repair) and older (downgrade) install.
pub fn decide(current: &Version, latest: &Version, check: bool, force: bool) -> Decision {
    if check {
        return Decision::CheckOnly;
    }
    match compare_versions(current, latest) {
        Ordering::Less => Decision::InstallNewer,
        Ordering::Equal => {
            if force {
                Decision::InstallForced
            } else {
                Decision::UpToDate
            }
        }
        Ordering::Greater => {
            if force {
                Decision::InstallForced
            } else {
                Decision::RefuseDowngrade
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePlan {
    Check {
        current: String,
        latest: String,
        target: String,
        update_available: bool,
        latest_is_older: bool,
    },
    UpToDate {
        current: String,
        latest: String,
    },
    RefuseDowngrade {
        current: String,
        latest: String,
    },
    Install {
        current: String,
        latest: String,
        target: String,
        forced: bool,
        assets: SelectedAssets,
    },
}

pub fn refusal_message(current: &str, latest: &str) -> String {
    format!(
        "refusing to downgrade ember {current} to older release {latest}; \
         if you really want the older version, re-run with --force"
    )
}

pub fn plan_update(
    current_version: &str,
    os: &str,
    arch: &str,
    release_json: &str,
    check: bool,
    force: bool,
) -> Result<UpdatePlan, String> {
    let current = parse_version_tag(current_version)
        .map_err(|e| format!("cannot parse current version: {e}"))?;
    let release: Release = serde_json::from_str(release_json)
        .map_err(|e| format!("invalid GitHub release response: {e}"))?;
    if release.draft {
        return Err(format!(
            "latest release {} is a draft; refusing",
            release.tag_name
        ));
    }
    let latest = parse_version_tag(&release.tag_name)
        .map_err(|e| format!("cannot parse release tag '{}': {e}", release.tag_name))?;
    let target = platform_target(os, arch)?;
    let ord = compare_versions(&current, &latest);
    Ok(match decide(&current, &latest, check, force) {
        Decision::CheckOnly => UpdatePlan::Check {
            current: current.to_string(),
            latest: latest.to_string(),
            target: target.to_string(),
            update_available: ord == Ordering::Less,
            latest_is_older: ord == Ordering::Greater,
        },
        Decision::UpToDate => UpdatePlan::UpToDate {
            current: current.to_string(),
            latest: latest.to_string(),
        },
        Decision::RefuseDowngrade => UpdatePlan::RefuseDowngrade {
            current: current.to_string(),
            latest: latest.to_string(),
        },
        Decision::InstallNewer | Decision::InstallForced => {
            let forced = ord != Ordering::Less;
            let assets = select_assets(&release, &latest.to_string(), target)?;
            UpdatePlan::Install {
                current: current.to_string(),
                latest: latest.to_string(),
                target: target.to_string(),
                forced,
                assets,
            }
        }
    })
}
