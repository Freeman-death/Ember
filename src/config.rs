//! Configuration, credentials resolution, and persistent settings.
//!
//! Credentials are read from the environment or a small set of local `.env`
//! files. They are never written into the repository and never logged.
//! The OpenRouter key already used by the existing Hermes profile is picked
//! up from its `.env` when `OPENROUTER_API_KEY` is not set in the environment,
//! so Ember can reuse the same key without copying it anywhere.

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

#[derive(Clone)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub workspace: PathBuf,
    pub fake_model: bool,
    pub permission_mode: String, // ask | allow | deny
    pub settings: Arc<Mutex<Settings>>,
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

pub fn resolve_db_path(data_dir: &Path) -> PathBuf {
    if let Ok(v) = std::env::var("EMBER_DB") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    data_dir.join("ember.db")
}

fn parse_env_file(path: &Path) -> HashMap<String, String> {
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
            if (val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\''))
            {
                if val.len() >= 2 {
                    val = val[1..val.len() - 1].to_string();
                }
            }
            out.insert(k.trim().to_string(), val);
        }
    }
    out
}

/// Resolve the OpenRouter API key without ever printing it.
/// Returns `Some(key)`; callers must not log the value.
pub fn resolve_openrouter_key() -> Option<String> {
    if let Ok(v) = std::env::var("OPENROUTER_API_KEY") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(v) = std::env::var("EMBER_ENV_FILE") {
        if !v.is_empty() {
            candidates.push(PathBuf::from(v));
        }
    }
    let home = home_dir();
    candidates.push(home.join(".hermes/profiles/software-builder/.env"));
    candidates.push(home.join(".hermes/.env"));
    candidates.push(home.join(".config/ember/.env"));
    candidates.push(PathBuf::from(".env"));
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

pub fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("True") | Ok("TRUE") | Ok("yes")
    )
}
