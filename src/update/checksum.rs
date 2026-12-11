use sha2::{Digest, Sha256};

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("{digest:x}")
}

/// Parse a release.sh `.sha256` file: `<64hex>  <bare-filename>` per line.
/// Exactly one non-empty line; the filename (with optional `*` binary marker)
/// must match when present.
pub fn parse_sha256_file(text: &str, expected_filename: &str) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 1 {
        return Err(format!(
            "checksum file for {expected_filename} must contain exactly one line, found {}",
            lines.len()
        ));
    }
    let tokens: Vec<&str> = lines[0].split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 2 {
        return Err(format!(
            "malformed checksum file for {expected_filename}: '{}'",
            lines[0].trim()
        ));
    }
    let hex = tokens[0];
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "malformed checksum '{hex}' in checksum file for {expected_filename}"
        ));
    }
    if tokens.len() == 2 {
        let name = tokens[1].trim_start_matches('*');
        if name != expected_filename {
            return Err(format!(
                "checksum file is for '{name}', expected a checksum of '{expected_filename}'"
            ));
        }
    }
    Ok(hex.to_ascii_lowercase())
}
