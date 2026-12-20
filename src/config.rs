//! Configuration, credentials resolution, and persistent settings.
//!
//! Credentials are read from the environment or a small set of local `.env`
//! files. They are never written into the repository and never logged.
//! Ember-native config lives under `~/.config/ember/` (T17 D1). Runtime
//! code never reads the Hermes home; the only exception is the explicit
//! `ember import hermes` command (see `import_hermes`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Persisted settings (data dir `settings.json`). Not secrets.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Settings {
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    /// Thread to reattach to on the next start (resume semantics).
    pub thread_id: Option<String>,
    pub workspace: Option<String>,
}

/// Budgeted-loop limits for a single turn / subagent fan-out.
///
/// `0` for `max_rounds_per_turn` / `max_total_tokens_per_turn` means
/// unlimited (the P0 behaviour). Defaults: rounds 0, tokens 0,
/// turn timeout 900s, subagent depth 1, concurrent subagents 4.
/// Child (worker thread) limits are finite by default: rounds 20,
/// total tokens 200000, tool calls 40, wall-clock timeout 600s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetConfig {
    pub max_rounds_per_turn: u64,
    pub max_total_tokens_per_turn: u64,
    pub turn_timeout_secs: i64,
    pub max_subagent_depth: usize,
    pub max_concurrent_subagents: usize,
    pub child_max_rounds: u64,
    pub child_max_total_tokens: u64,
    pub child_max_tool_calls: u64,
    pub child_timeout_secs: i64,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_rounds_per_turn: 0,
            max_total_tokens_per_turn: 0,
            turn_timeout_secs: 900,
            max_subagent_depth: 1,
            max_concurrent_subagents: 4,
            child_max_rounds: 20,
            child_max_total_tokens: 200_000,
            child_max_tool_calls: 40,
            child_timeout_secs: 600,
        }
    }
}

fn parse_budget_u64(raw: Option<String>, default: u64) -> u64 {
    let Some(v) = raw else {
        return default;
    };
    let v = v.trim();
    if v.is_empty() {
        return default;
    }
    v.parse::<u64>().unwrap_or(default)
}

fn parse_budget_usize(raw: Option<String>, default: usize) -> usize {
    let Some(v) = raw else {
        return default;
    };
    let v = v.trim();
    if v.is_empty() {
        return default;
    }
    v.parse::<usize>().unwrap_or(default)
}

fn parse_budget_i64(raw: Option<String>, default: i64) -> i64 {
    let Some(v) = raw else {
        return default;
    };
    let v = v.trim();
    if v.is_empty() {
        return default;
    }
    match v.parse::<i64>() {
        Ok(n) if n >= 0 => n,
        _ => default,
    }
}

impl BudgetConfig {
    /// Build a budget config from a lookup closure (e.g. env lookup or a
    /// test map). Empty, invalid, or negative values fall back to that
    /// field's default; a parsed `"0"` stays `0` (unlimited for
    /// rounds/tokens).
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let defaults = Self::default();
        Self {
            max_rounds_per_turn: parse_budget_u64(
                lookup("EMBER_MAX_ROUNDS_PER_TURN"),
                defaults.max_rounds_per_turn,
            ),
            max_total_tokens_per_turn: parse_budget_u64(
                lookup("EMBER_MAX_TOKENS_PER_TURN"),
                defaults.max_total_tokens_per_turn,
            ),
            turn_timeout_secs: parse_budget_i64(
                lookup("EMBER_TURN_TIMEOUT_SECS"),
                defaults.turn_timeout_secs,
            ),
            max_subagent_depth: parse_budget_usize(
                lookup("EMBER_MAX_SUBAGENT_DEPTH"),
                defaults.max_subagent_depth,
            ),
            max_concurrent_subagents: parse_budget_usize(
                lookup("EMBER_MAX_CONCURRENT_SUBAGENTS"),
                defaults.max_concurrent_subagents,
            ),
            child_max_rounds: parse_budget_u64(
                lookup("EMBER_CHILD_MAX_ROUNDS"),
                defaults.child_max_rounds,
            ),
            child_max_total_tokens: parse_budget_u64(
                lookup("EMBER_CHILD_MAX_TOKENS"),
                defaults.child_max_total_tokens,
            ),
            child_max_tool_calls: parse_budget_u64(
                lookup("EMBER_CHILD_MAX_TOOL_CALLS"),
                defaults.child_max_tool_calls,
            ),
            child_timeout_secs: parse_budget_i64(
                lookup("EMBER_CHILD_TIMEOUT_SECS"),
                defaults.child_timeout_secs,
            ),
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
}

/// P2 workflow limits. Env-only (like `BudgetConfig`), passed explicitly
/// to the workflow engine rather than widening `AppConfig`.
/// `max_rework_attempts` is a hard cap: exceeding it escalates the run to
/// the operator instead of looping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowConfig {
    pub max_rework_attempts: u64,
}

impl Default for WorkflowConfig {
    fn default() -> Self {
        Self {
            max_rework_attempts: 3,
        }
    }
}

impl WorkflowConfig {
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let defaults = Self::default();
        Self {
            max_rework_attempts: parse_budget_u64(
                lookup("EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS"),
                defaults.max_rework_attempts,
            ),
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
}

#[derive(Clone)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub workspace: PathBuf,
    /// User skills dir for slice-6 discovery (default
    /// `~/.config/ember/skills`, override via `EMBER_USER_SKILLS_DIR`).
    pub user_skills_dir: PathBuf,
    pub fake_model: bool,
    pub permission_mode: String, // ask | allow | deny
    pub settings: Arc<Mutex<Settings>>,
    pub budget: BudgetConfig,
}

impl AppConfig {
    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn load_settings(&self) -> Settings {
        let path = self.settings_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Settings::default(),
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        let tmp = self.data_dir.join("settings.json.tmp");
        let text = serde_json::to_string_pretty(settings)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, self.settings_path())
    }

    pub fn update_settings<F: FnOnce(&mut Settings)>(&self, f: F) {
        let mut current = self.load_settings();
        f(&mut current);
        let _ = self.save_settings(&current);
        if let Ok(mut guard) = self.settings.lock() {
            *guard = current;
        }
    }

    pub fn current_settings(&self) -> Settings {
        if let Ok(guard) = self.settings.lock() {
            guard.clone()
        } else {
            self.load_settings()
        }
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn resolve_data_dir() -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_DATA_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    if let Ok(v) = std::env::var("XDG_DATA_HOME") {
        if !v.is_empty() {
            return PathBuf::from(v).join("ember");
        }
    }
    home_dir().join(".ember")
}

/// Ember-native config home (T17 D1): `~/.config/ember`.
pub fn ember_config_home(home: &Path) -> PathBuf {
    home.join(".config").join("ember")
}

/// Ember-native env file: `~/.config/ember/.env`.
pub fn ember_env_file(home: &Path) -> PathBuf {
    ember_config_home(home).join(".env")
}

/// Default user skills dir under `home` (T17 D1): `~/.config/ember/skills`.
pub fn default_user_skills_dir(home: &Path) -> PathBuf {
    ember_config_home(home).join("skills")
}

/// Skills-dir resolution with explicit inputs (testable without env mutation).
pub fn resolve_user_skills_dir_from(home: &Path, override_dir: Option<&str>) -> PathBuf {
    if let Some(v) = override_dir {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    default_user_skills_dir(home)
}

pub fn resolve_user_skills_dir() -> PathBuf {
    resolve_user_skills_dir_from(
        &home_dir(),
        std::env::var("EMBER_USER_SKILLS_DIR").ok().as_deref(),
    )
}

pub fn resolve_db_path(data_dir: &Path) -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_DB") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    data_dir.join("ember.db")
}

pub(crate) fn parse_env_file(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let mut val = v.trim().to_string();
            if ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
                && val.len() >= 2
            {
                val = val[1..val.len() - 1].to_string();
            }
            out.insert(k.trim().to_string(), val);
        }
    }
    out
}

/// Resolve the OpenRouter API key without ever printing it, from explicit
/// inputs (testable without env mutation). Precedence (T17 D1):
/// `OPENROUTER_API_KEY` env, `EMBER_ENV_FILE`, `~/.config/ember/.env`,
/// `./.env` (relative to `cwd`). Never reads any Hermes path.
pub fn resolve_openrouter_key_from(
    home: &Path,
    cwd: &Path,
    env_key: Option<&str>,
    env_file: Option<&str>,
) -> Option<String> {
    if let Some(v) = env_key {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(v) = env_file {
        if !v.is_empty() {
            candidates.push(PathBuf::from(v));
        }
    }
    candidates.push(ember_env_file(home));
    candidates.push(cwd.join(".env"));
    for path in candidates {
        let map = parse_env_file(&path);
        if let Some(v) = map.get("OPENROUTER_API_KEY") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Resolve the OpenRouter API key without ever printing it.
/// Returns `Some(key)`; callers must not log the value.
pub fn resolve_openrouter_key() -> Option<String> {
    resolve_openrouter_key_from(
        &home_dir(),
        &PathBuf::from("."),
        std::env::var("OPENROUTER_API_KEY").ok().as_deref(),
        std::env::var("EMBER_ENV_FILE").ok().as_deref(),
    )
}

pub fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("True") | Ok("TRUE") | Ok("yes")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_map(map: HashMap<String, String>) -> BudgetConfig {
        BudgetConfig::from_lookup(move |name| map.get(name).cloned())
    }

    fn map_of(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn budget_defaults_when_absent() {
        let budget = from_map(HashMap::new());
        assert_eq!(budget, BudgetConfig::default());
        assert_eq!(budget.max_rounds_per_turn, 0);
        assert_eq!(budget.max_total_tokens_per_turn, 0);
        assert_eq!(budget.turn_timeout_secs, 900);
        assert_eq!(budget.max_subagent_depth, 1);
        assert_eq!(budget.max_concurrent_subagents, 4);
        assert_eq!(budget.child_max_rounds, 20);
        assert_eq!(budget.child_max_total_tokens, 200_000);
        assert_eq!(budget.child_max_tool_calls, 40);
        assert_eq!(budget.child_timeout_secs, 600);
    }

    #[test]
    fn budget_valid_overrides() {
        let budget = from_map(map_of(&[
            ("EMBER_MAX_ROUNDS_PER_TURN", "12"),
            ("EMBER_MAX_TOKENS_PER_TURN", "50000"),
            ("EMBER_TURN_TIMEOUT_SECS", "60"),
            ("EMBER_MAX_SUBAGENT_DEPTH", "3"),
            ("EMBER_MAX_CONCURRENT_SUBAGENTS", "8"),
        ]));
        assert_eq!(budget.max_rounds_per_turn, 12);
        assert_eq!(budget.max_total_tokens_per_turn, 50_000);
        assert_eq!(budget.turn_timeout_secs, 60);
        assert_eq!(budget.max_subagent_depth, 3);
        assert_eq!(budget.max_concurrent_subagents, 8);
    }

    #[test]
    fn budget_invalid_values_fall_back_to_defaults() {
        let budget = from_map(map_of(&[
            ("EMBER_MAX_ROUNDS_PER_TURN", "not-a-number"),
            ("EMBER_MAX_TOKENS_PER_TURN", ""),
            ("EMBER_TURN_TIMEOUT_SECS", "-5"),
            ("EMBER_MAX_SUBAGENT_DEPTH", "-1"),
            ("EMBER_MAX_CONCURRENT_SUBAGENTS", "abc"),
        ]));
        assert_eq!(budget, BudgetConfig::default());
    }

    #[test]
    fn budget_negative_and_empty_each_field_fall_back() {
        // Negative timeout is the i64 field: must fall back, not stay negative.
        let budget = from_map(map_of(&[("EMBER_TURN_TIMEOUT_SECS", "-1")]));
        assert_eq!(budget.turn_timeout_secs, 900);
        // Empty strings fall back per-field while valid neighbours apply.
        let budget = from_map(map_of(&[
            ("EMBER_MAX_ROUNDS_PER_TURN", "  "),
            ("EMBER_MAX_TOKENS_PER_TURN", "1234"),
            ("EMBER_TURN_TIMEOUT_SECS", ""),
            ("EMBER_MAX_SUBAGENT_DEPTH", "2"),
            ("EMBER_MAX_CONCURRENT_SUBAGENTS", ""),
        ]));
        assert_eq!(budget.max_rounds_per_turn, 0);
        assert_eq!(budget.max_total_tokens_per_turn, 1234);
        assert_eq!(budget.turn_timeout_secs, 900);
        assert_eq!(budget.max_subagent_depth, 2);
        assert_eq!(budget.max_concurrent_subagents, 4);
    }

    #[test]
    fn budget_zero_stays_zero_for_rounds_and_tokens() {
        let budget = from_map(map_of(&[
            ("EMBER_MAX_ROUNDS_PER_TURN", "0"),
            ("EMBER_MAX_TOKENS_PER_TURN", "0"),
        ]));
        assert_eq!(budget.max_rounds_per_turn, 0);
        assert_eq!(budget.max_total_tokens_per_turn, 0);
        // Untouched fields keep their defaults.
        assert_eq!(budget.turn_timeout_secs, 900);
        assert_eq!(budget.max_subagent_depth, 1);
        assert_eq!(budget.max_concurrent_subagents, 4);
    }

    #[test]
    fn budget_child_valid_overrides() {
        let budget = from_map(map_of(&[
            ("EMBER_CHILD_MAX_ROUNDS", "7"),
            ("EMBER_CHILD_MAX_TOKENS", "123456"),
            ("EMBER_CHILD_MAX_TOOL_CALLS", "9"),
            ("EMBER_CHILD_TIMEOUT_SECS", "42"),
        ]));
        assert_eq!(budget.child_max_rounds, 7);
        assert_eq!(budget.child_max_total_tokens, 123_456);
        assert_eq!(budget.child_max_tool_calls, 9);
        assert_eq!(budget.child_timeout_secs, 42);
        // Root fields keep their defaults.
        assert_eq!(budget.max_rounds_per_turn, 0);
        assert_eq!(budget.turn_timeout_secs, 900);
    }

    #[test]
    fn budget_child_invalid_values_fall_back_to_defaults() {
        let budget = from_map(map_of(&[
            ("EMBER_CHILD_MAX_ROUNDS", "not-a-number"),
            ("EMBER_CHILD_MAX_TOKENS", ""),
            ("EMBER_CHILD_MAX_TOOL_CALLS", "-3"),
            ("EMBER_CHILD_TIMEOUT_SECS", "-1"),
        ]));
        assert_eq!(budget.child_max_rounds, 20);
        assert_eq!(budget.child_max_total_tokens, 200_000);
        assert_eq!(budget.child_max_tool_calls, 40);
        assert_eq!(budget.child_timeout_secs, 600);
    }

    #[test]
    fn budget_child_zero_stays_zero_and_empty_falls_back() {
        let budget = from_map(map_of(&[
            ("EMBER_CHILD_MAX_ROUNDS", "0"),
            ("EMBER_CHILD_MAX_TOKENS", "0"),
            ("EMBER_CHILD_MAX_TOOL_CALLS", "  "),
            ("EMBER_CHILD_TIMEOUT_SECS", ""),
        ]));
        assert_eq!(budget.child_max_rounds, 0);
        assert_eq!(budget.child_max_total_tokens, 0);
        assert_eq!(budget.child_max_tool_calls, 40);
        assert_eq!(budget.child_timeout_secs, 600);
    }

    fn write_env(path: &Path, key: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, format!("OPENROUTER_API_KEY={key}\n")).unwrap();
    }

    #[test]
    fn key_resolution_ignores_planted_hermes_sentinels() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let cwd = td.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        write_env(
            &home.join(".hermes/profiles/software-builder/.env"),
            "sentinel-profile-key",
        );
        write_env(&home.join(".hermes/.env"), "sentinel-home-key");
        assert_eq!(resolve_openrouter_key_from(&home, &cwd, None, None), None);
    }

    #[test]
    fn key_resolution_ember_native_precedence_and_overrides_win() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let cwd = td.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        write_env(&home.join(".hermes/.env"), "sentinel-home-key");
        write_env(&ember_env_file(&home), "ember-config-key");
        write_env(&cwd.join(".env"), "cwd-key");
        // Env var beats every file.
        assert_eq!(
            resolve_openrouter_key_from(&home, &cwd, Some(" env-key "), None).as_deref(),
            Some("env-key")
        );
        // EMBER_ENV_FILE beats ~/.config/ember/.env and ./.env.
        let extra = td.path().join("extra.env");
        write_env(&extra, "extra-file-key");
        assert_eq!(
            resolve_openrouter_key_from(&home, &cwd, None, Some(extra.to_str().unwrap()))
                .as_deref(),
            Some("extra-file-key")
        );
        // ~/.config/ember/.env beats ./.env.
        assert_eq!(
            resolve_openrouter_key_from(&home, &cwd, None, None).as_deref(),
            Some("ember-config-key")
        );
        // Without the config-home file, ./.env is used.
        std::fs::remove_file(ember_env_file(&home)).unwrap();
        assert_eq!(
            resolve_openrouter_key_from(&home, &cwd, None, None).as_deref(),
            Some("cwd-key")
        );
    }

    #[test]
    fn skills_dir_default_is_ember_native_and_override_wins() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        assert_eq!(
            resolve_user_skills_dir_from(&home, None),
            home.join(".config/ember/skills")
        );
        assert_eq!(
            resolve_user_skills_dir_from(&home, Some("")),
            home.join(".config/ember/skills")
        );
        assert_eq!(
            resolve_user_skills_dir_from(&home, Some("/tmp/custom-skills")),
            PathBuf::from("/tmp/custom-skills")
        );
        assert_eq!(ember_env_file(&home), home.join(".config/ember/.env"));
    }
}
