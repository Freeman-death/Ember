use std::path::Path;

use super::install::install_downloaded;
use super::plan::{plan_update, refusal_message, UpdatePlan};
use super::release::SelectedAssets;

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
/// downloader/smoke closures. All fields are borrows/`bool`, so the
/// bundle is `Copy` and passed by value without cloning anything.
#[derive(Debug, Clone, Copy)]
pub struct ExecuteParams<'a> {
    pub current_version: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    pub exe: &'a Path,
    pub release_json: &'a str,
    pub check: bool,
    pub force: bool,
}

fn check_outcome(
    current: String,
    latest: String,
    target: String,
    update_available: bool,
    latest_is_older: bool,
) -> UpdateOutcome {
    UpdateOutcome {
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
    }
}

fn download_asset<F>(download: &mut F, url: &str, name: &str) -> Result<Vec<u8>, String>
where
    F: FnMut(&str) -> Result<Vec<u8>, String>,
{
    download(url).map_err(|e| format!("failed to download {name}: {e}; nothing was changed"))
}

struct InstallPlanFields {
    current: String,
    latest: String,
    target: String,
    forced: bool,
    assets: SelectedAssets,
}

fn install_plan_outcome<F>(
    exe: &Path,
    plan: InstallPlanFields,
    download: &mut F,
    smoke: &dyn Fn(&Path, &str) -> Result<(), String>,
) -> Result<UpdateOutcome, String>
where
    F: FnMut(&str) -> Result<Vec<u8>, String>,
{
    let InstallPlanFields {
        current,
        latest,
        target,
        forced,
        assets,
    } = plan;
    let checksum_text = download_asset(download, &assets.checksum_url, &assets.checksum_name)?;
    let tarball = download_asset(download, &assets.tarball_url, &assets.tarball_name)?;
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
        } => Ok(check_outcome(
            current,
            latest,
            target,
            update_available,
            latest_is_older,
        )),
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
        } => install_plan_outcome(
            exe,
            InstallPlanFields {
                current,
                latest,
                target,
                forced,
                assets,
            },
            download,
            smoke,
        ),
    }
}
