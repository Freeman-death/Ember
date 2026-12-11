use std::path::Path;

use super::install::install_downloaded;
use super::plan::{plan_update, refusal_message, UpdatePlan};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    CheckUpdateAvailable,
    CheckUpToDate,
    CheckLatestOlder,
    UpToDate,
    Installed,
    InstalledForced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub current_version: String,
    pub latest_version: String,
    pub target: String,
    pub action: Action,
}

/// Inputs for [`execute_update_with_downloader`] besides the injected
/// downloader/smoke closures.
pub struct ExecuteParams<'a> {
    pub current_version: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    pub exe: &'a Path,
    pub release_json: &'a str,
    pub check: bool,
    pub force: bool,
}

pub fn execute_update_with_downloader<F>(
    params: ExecuteParams<'_>,
    download: &mut F,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<UpdateOutcome, String>
where
    F: FnMut(&str) -> Result<Vec<u8>, String>,
{
    let ExecuteParams {
        current_version,
        os,
        arch,
        exe,
        release_json,
        check,
        force,
    } = params;
    let plan = plan_update(current_version, os, arch, release_json, check, force)?;
    match plan {
        UpdatePlan::Check {
            current,
            latest,
            target,
            update_available,
            latest_is_older,
        } => Ok(UpdateOutcome {
            current_version: current,
            latest_version: latest,
            target,
            action: if update_available {
                Action::CheckUpdateAvailable
            } else if latest_is_older {
                Action::CheckLatestOlder
            } else {
                Action::CheckUpToDate
            },
        }),
        UpdatePlan::UpToDate { current, latest } => Ok(UpdateOutcome {
            action: Action::UpToDate,
            current_version: current,
            latest_version: latest,
            target: String::new(),
        }),
        UpdatePlan::RefuseDowngrade { current, latest } => Err(refusal_message(&current, &latest)),
        UpdatePlan::Install {
            current,
            latest,
            target,
            forced,
            assets,
        } => {
            let checksum_text = download(&assets.checksum_url).map_err(|e| {
                format!(
                    "failed to download {}: {e}; nothing was changed",
                    assets.checksum_name
                )
            })?;
            let tarball = download(&assets.tarball_url).map_err(|e| {
                format!(
                    "failed to download {}: {e}; nothing was changed",
                    assets.tarball_name
                )
            })?;
            install_downloaded(
                exe,
                &latest,
                &assets.tarball_name,
                &tarball,
                &checksum_text,
                smoke,
            )?;
            Ok(UpdateOutcome {
                current_version: current,
                latest_version: latest,
                target,
                action: if forced {
                    Action::InstalledForced
                } else {
                    Action::Installed
                },
            })
        }
    }
}
