use serde::Deserialize;

use super::REPO_SLUG;

pub fn platform_target(os: &str, arch: &str) -> Result<&'static str, String> {
    match (os, arch) {
        ("macos", "aarch64") => Ok("macos-arm64"),
        ("linux", "x86_64") => Ok("linux-x86_64"),
        _ => Err(format!(
            "unsupported platform {os}-{arch}: ember releases are built only for \
             macos-arm64 and linux-x86_64; download a release manually from \
             https://github.com/{REPO_SLUG}/releases"
        )),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedAssets {
    pub tarball_name: String,
    pub tarball_url: String,
    pub checksum_name: String,
    pub checksum_url: String,
}

/// Exact-name asset selection per scripts/release.sh naming. Both the
/// platform tarball and its `.sha256` must exist.
pub fn select_assets(
    release: &Release,
    version: &str,
    target: &str,
) -> Result<SelectedAssets, String> {
    let tarball_name = format!("ember-{version}-{target}.tar.gz");
    let checksum_name = format!("{tarball_name}.sha256");
    let find = |name: &str| -> Result<&ReleaseAsset, String> {
        let mut hits = release.assets.iter().filter(|a| a.name == name);
        match (hits.next(), hits.next()) {
            (Some(asset), None) => Ok(asset),
            (Some(_), Some(_)) => Err(format!("release v{version} has duplicate asset '{name}'")),
            (None, _) => Err(format!(
                "release v{version} has no asset '{name}' (assets present: {}); nothing was downloaded or installed",
                release
                    .assets
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    };
    let tarball = find(&tarball_name)?;
    let checksum = find(&checksum_name)?;
    Ok(SelectedAssets {
        tarball_name,
        tarball_url: tarball.browser_download_url.clone(),
        checksum_name,
        checksum_url: checksum.browser_download_url.clone(),
    })
}
