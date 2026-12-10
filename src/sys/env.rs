//! Child-process environment allowlist (T00 Q6).
//!
//! Replaces the former name-pattern denylist (strip anything
//! containing `API_KEY`/`SECRET`/`TOKEN`/…), which leaked any
//! secret whose name did not match a pattern — e.g. `MY_WEIRD_KEY`.
//! Now a child inherits **only**:
//!
//! * exact names in [`ALLOWLIST_EXACT`]
//!   (`PATH, HOME, USER, LOGNAME, SHELL, LANG, TERM, TMPDIR, TZ, PWD`),
//! * names starting with `LC_` (locale variables),
//! * names listed in `EMBER_SHELL_ENV_ALLOW` (comma-separated; an
//!   entry ending in `*` is a prefix pattern, so `FOO_*` allows
//!   `FOO_BAR`; any other entry is an exact name).
//!
//! Matching is case-sensitive (unix env names are). Everything
//! else is dropped via `env_clear`, including `EMBER_SHELL_ENV_ALLOW`
//! itself unless the operator lists it explicitly.

use std::ffi::OsString;
use std::process::Command;

/// Env var that carries the operator's extra allowlist.
pub const ALLOW_ENV_VAR: &str = "EMBER_SHELL_ENV_ALLOW";

/// Exact names always inherited by child processes.
pub const ALLOWLIST_EXACT: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TERM", "TMPDIR", "TZ", "PWD",
];

/// Whether `name` may be inherited by a child process, given the
/// operator's extra allowlist spec (`EMBER_SHELL_ENV_ALLOW` value).
pub fn env_name_allowed(name: &str, extra_spec: Option<&str>) -> bool {
    if ALLOWLIST_EXACT.contains(&name) || name.starts_with("LC_") {
        return true;
    }
    let Some(spec) = extra_spec else {
        return false;
    };
    spec.split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .any(|entry| match entry.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == entry,
        })
}

/// Filter `vars` down to the allowlisted subset (pure; testable
/// without spawning or mutating process env).
pub fn filtered_env<I>(vars: I, extra_spec: Option<&str>) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    vars.into_iter()
        .filter(|(k, _)| {
            k.to_str()
                .is_some_and(|name| env_name_allowed(name, extra_spec))
        })
        .collect()
}

/// Clear `cmd`'s inherited environment and re-add only the
/// allowlisted variables from the current process environment.
pub fn apply_allowlisted_env(cmd: &mut Command) {
    let extra = std::env::var(ALLOW_ENV_VAR).ok();
    cmd.env_clear();
    for (k, v) in filtered_env(std::env::vars_os(), extra.as_deref()) {
        cmd.env(&k, &v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    #[test]
    fn allowlist_keeps_path_home_and_lc_but_drops_everything_else() {
        let kept = filtered_env(
            vars(&[
                ("PATH", "/usr/bin"),
                ("HOME", "/home/u"),
                ("LC_ALL", "C.UTF-8"),
                ("LANG", "en_US.UTF-8"),
                ("MY_WEIRD_KEY", "s3cr3t"),
                ("OPENROUTER_API_KEY", "sk-x"),
                ("AWS_SECRET_ACCESS_KEY", "x"),
                ("EMBER_SHELL_ENV_ALLOW", "MY_WEIRD_KEY"),
            ]),
            None,
        );
        let names: Vec<String> = kept
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["PATH", "HOME", "LC_ALL", "LANG"]);
    }

    #[test]
    fn extra_spec_exact_and_prefix_entries() {
        assert!(env_name_allowed("MY_WEIRD_KEY", Some("MY_WEIRD_KEY")));
        assert!(env_name_allowed("X_CUSTOM_FOO", Some("X_CUSTOM_*")));
        assert!(!env_name_allowed("X_OTHER", Some("X_CUSTOM_*")));
        assert!(!env_name_allowed("MY_WEIRD_KEY2", Some("MY_WEIRD_KEY")));
        // Whitespace and empty entries are tolerated.
        assert!(env_name_allowed("FOO", Some(" , FOO ,")));
        assert!(!env_name_allowed("FOO", Some("")));
        assert!(!env_name_allowed("FOO", None));
        // Case-sensitive: lowercase lookalikes are not the allowlisted names.
        assert!(!env_name_allowed("path", None));
    }
}
