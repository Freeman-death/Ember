use std::io::Read;

const MAX_TAR_ENTRIES: usize = 16;
const MAX_EMBER_BYTES: u64 = 256 * 1024 * 1024;

/// Validate a release tarball and return the bytes of the sole `ember`
/// regular file. Writes nothing. Rejects absolute/`..`/subdir paths,
/// symlinks and every other entry type, duplicates, and missing `ember`.
pub fn extract_ember(tar_gz: &[u8]) -> Result<Vec<u8>, String> {
    let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(tar_gz));
    let mut archive = tar::Archive::new(decoder);
    let mut ember: Option<Vec<u8>> = None;
    let mut count = 0usize;
    let entries = archive
        .entries()
        .map_err(|e| format!("invalid tarball (cannot list entries): {e}"))?;
    for entry in entries {
        count += 1;
        if count > MAX_TAR_ENTRIES {
            return Err(format!(
                "tarball has more than {MAX_TAR_ENTRIES} entries; refusing"
            ));
        }
        let entry = entry.map_err(|e| format!("invalid tarball entry: {e}"))?;
        let header = entry.header();
        let entry_type = header.entry_type();
        let raw_path = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("tar entry with unreadable path: {e}"))?;
        if entry_type == tar::EntryType::Regular {
            match raw_path.as_str() {
                "ember" => {
                    if ember.is_some() {
                        return Err("tarball contains duplicate 'ember' entries; refusing".into());
                    }
                    let header_size = header
                        .size()
                        .map_err(|e| format!("tarball 'ember' entry has unreadable size: {e}"))?;
                    if header_size > MAX_EMBER_BYTES {
                        return Err(format!(
                            "tarball 'ember' entry is implausibly large ({header_size} bytes)"
                        ));
                    }
                    let mut bytes = Vec::new();
                    entry
                        .take(MAX_EMBER_BYTES + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|e| format!("failed to read 'ember' from tarball: {e}"))?;
                    if bytes.len() as u64 > MAX_EMBER_BYTES {
                        return Err("'ember' entry exceeds size limit; refusing".into());
                    }
                    ember = Some(bytes);
                }
                // Shipped by scripts/release.sh alongside the binary; never extracted.
                "README.md" => {}
                other => {
                    return Err(format!(
                        "refusing to extract unexpected tar entry '{other}': only a regular file named exactly 'ember' is accepted"
                    ));
                }
            }
        } else if entry_type == tar::EntryType::Directory && (raw_path == "." || raw_path == "./") {
            // Harmless container entry emitted by some tar versions.
        } else {
            return Err(format!(
                "refusing tar entry '{raw_path}' of non-regular type {entry_type:?}: only a regular file named exactly 'ember' is accepted"
            ));
        }
    }
    ember.ok_or_else(|| "tarball contains no regular file named 'ember'; refusing".to_string())
}
