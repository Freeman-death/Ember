use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.core[0], self.core[1], self.core[2])?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

/// Parse `v1.2.3`, `1.2.3`, `1.2.3-rc.1`, `1.2.3+build` (build ignored).
pub fn parse_version_tag(tag: &str) -> Result<Version, String> {
    let raw = tag.trim();
    let stripped = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let (core_str, pre_str) = match stripped.split_once('+') {
        Some((c, _build)) => (c, None),
        None => (stripped, None),
    };
    let (core_str, pre_str) = match core_str.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (core_str, pre_str),
    };
    let mut core = [0u64; 3];
    let parts: Vec<&str> = core_str.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "invalid version '{tag}': expected <major>.<minor>.<patch>"
        ));
    }
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "invalid version '{tag}': non-numeric core component '{part}'"
            ));
        }
        core[i] = part
            .parse::<u64>()
            .map_err(|_| format!("invalid version '{tag}': core component too large"))?;
    }
    let mut pre = Vec::new();
    if let Some(p) = pre_str {
        if p.is_empty() {
            return Err(format!("invalid version '{tag}': empty prerelease"));
        }
        for ident in p.split('.') {
            if ident.is_empty() {
                return Err(format!(
                    "invalid version '{tag}': empty prerelease identifier"
                ));
            }
            pre.push(ident.to_string());
        }
    }
    Ok(Version { core, pre })
}

fn compare_pre(a: &[String], b: &[String]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater, // release > prerelease
        (false, true) => Ordering::Less,
        (false, false) => {
            for i in 0..a.len().max(b.len()) {
                let (x, y) = (a.get(i), b.get(i));
                let ord = match (x, y) {
                    (None, Some(_)) => Ordering::Less,
                    (Some(_), None) => Ordering::Greater,
                    (Some(x), Some(y)) => {
                        let (xnum, ynum) = (
                            x.parse::<u64>()
                                .ok()
                                .filter(|_| x.bytes().all(|c| c.is_ascii_digit())),
                            y.parse::<u64>()
                                .ok()
                                .filter(|_| y.bytes().all(|c| c.is_ascii_digit())),
                        );
                        match (xnum, ynum) {
                            (Some(xn), Some(yn)) => xn.cmp(&yn),
                            (Some(_), None) => Ordering::Less, // numeric < alphanumeric
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => x.cmp(y),
                        }
                    }
                    (None, None) => Ordering::Equal,
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        }
    }
}

pub fn compare_versions(a: &Version, b: &Version) -> Ordering {
    a.core
        .cmp(&b.core)
        .then_with(|| compare_pre(&a.pre, &b.pre))
}
