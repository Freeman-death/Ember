//! Structured daemon logging (T01 slice 4, step 3).
//!
//! One JSON object per line in `<data-dir>/logs/daemon.log`, with
//! bounded rotation (`max_bytes` per file, `backups` older files kept).
//! Plain `serde_json` + `std::fs`; no new crate and no logging
//! framework.
//!
//! **Never log event payloads, prompts, message bodies or
//! credentials.** The daemon's own call sites only pass identifiers
//! (`kind`, `id`), counters and static outcome words; the only free
//! text that reaches the file comes from [`Db`](crate::store::Db)
//! error variants, which are already sanitized at their boundary.
//! Every value is additionally reduced to one JSON-safe line, so a
//! crafted multi-line value cannot forge an extra log record.

use crate::store::now_unix;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Log file name inside `<data-dir>/logs/`.
pub const LOG_FILE_NAME: &str = "daemon.log";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogConfig {
    /// `<data-dir>/logs/daemon.log`.
    pub path: PathBuf,
    /// Rotate before a line would push the file past this size.
    pub max_bytes: u64,
    /// Rotated files kept (`.1` … `.backups`).
    pub backups: usize,
}

impl LogConfig {
    pub fn in_data_dir(data_dir: &Path, max_bytes: u64, backups: usize) -> Self {
        LogConfig {
            path: data_dir.join("logs").join(LOG_FILE_NAME),
            max_bytes: max_bytes.max(1),
            backups,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

/// A logged field value: static/numeric only (see the module note on
/// payload-free logging).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldValue<'a> {
    Text(&'a str),
    Number(i64),
}

#[derive(Debug)]
pub struct JsonLogger {
    config: LogConfig,
    file: Option<std::fs::File>,
    written: u64,
}

impl JsonLogger {
    /// Open (creating dirs) the log in append mode. The current size is
    /// read back so rotation is correct across restarts.
    pub fn open(config: LogConfig) -> std::io::Result<JsonLogger> {
        if let Some(parent) = config.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = open_append(&config.path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(JsonLogger {
            config,
            file: Some(file),
            written,
        })
    }

    pub fn path(&self) -> &Path {
        &self.config.path
    }

    /// Append one JSON line. A logging failure must never take the
    /// queue down, so write errors are swallowed (the daemon keeps
    /// claiming work); the file handle is simply retried next call.
    pub fn log(&mut self, level: Level, event: &str, fields: &[(&str, FieldValue<'_>)]) {
        let line = match render_line(level, event, fields) {
            Ok(line) => line,
            Err(_) => return,
        };
        let _ = self.write_line(&line);
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let bytes = line.len() as u64 + 1;
        if self.written > 0 && self.written.saturating_add(bytes) > self.config.max_bytes {
            self.rotate()?;
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
        }
        self.written = self.written.saturating_add(bytes);
        Ok(())
    }

    /// `daemon.log` -> `daemon.log.1`, shifting `.1`..`.n` first so at
    /// most `backups` rotated files are kept.
    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        let base = &self.config.path;
        if self.config.backups > 0 {
            for idx in (1..self.config.backups).rev() {
                let from = rotated_path(base, idx);
                if from.exists() {
                    let _ = std::fs::rename(&from, rotated_path(base, idx + 1));
                }
            }
            if base.exists() {
                let _ = std::fs::rename(base, rotated_path(base, 1));
            }
        }
        // With `backups == 0` the current file is truncated in place.
        self.file = Some(open_append_truncating(base, self.config.backups == 0)?);
        self.written = 0;
        Ok(())
    }
}

fn rotated_path(base: &Path, idx: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{idx}"));
    PathBuf::from(name)
}

fn open_append(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

fn open_append_truncating(path: &Path, truncate: bool) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(path)
}

fn render_line(
    level: Level,
    event: &str,
    fields: &[(&str, FieldValue<'_>)],
) -> Result<String, serde_json::Error> {
    let mut map = serde_json::Map::new();
    map.insert("ts".to_string(), serde_json::json!(now_unix()));
    map.insert("level".to_string(), serde_json::json!(level.as_str()));
    map.insert("event".to_string(), serde_json::json!(sanitize(event)));
    for (key, value) in fields {
        let value = match value {
            FieldValue::Text(text) => serde_json::json!(sanitize(text)),
            FieldValue::Number(n) => serde_json::json!(n),
        };
        map.insert(sanitize(key), value);
    }
    serde_json::to_string(&serde_json::Value::Object(map))
}

/// Reduce a value to a single JSON-safe line: control characters
/// (newlines included) become spaces so a value can never forge a
/// second record or split a field.
fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read log dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for path in entries {
            out.push((
                path.clone(),
                std::fs::read_to_string(&path).expect("read log"),
            ));
        }
        out
    }

    #[test]
    fn writes_one_json_object_per_line() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut logger =
            JsonLogger::open(LogConfig::in_data_dir(td.path(), 1 << 20, 3)).expect("open logger");
        logger.log(
            Level::Info,
            "daemon.start",
            &[
                ("pid", FieldValue::Number(7)),
                ("drain_secs", FieldValue::Number(30)),
            ],
        );
        logger.log(Level::Warn, "daemon.signal", &[]);
        let text = std::fs::read_to_string(logger.path()).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let value: serde_json::Value = serde_json::from_str(line).expect("json line");
            assert!(value.get("ts").is_some() && value.get("event").is_some());
        }
        assert!(text.contains("\"level\":\"warn\""));
    }

    #[test]
    fn rotates_within_the_backup_bound() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut logger =
            JsonLogger::open(LogConfig::in_data_dir(td.path(), 200, 2)).expect("open logger");
        for i in 0..40 {
            logger.log(Level::Info, "tick", &[("i", FieldValue::Number(i))]);
        }
        let files = read_all(&td.path().join("logs"));
        assert!(
            files.len() <= 3,
            "current + 2 backups only, got {:?}",
            files
                .iter()
                .map(|(p, _)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
        );
        assert!(
            files.len() >= 2,
            "rotation must have produced at least one backup"
        );
        for (path, text) in files {
            assert!(
                text.len() <= 400,
                "{} exceeds bound: {}",
                path.display(),
                text.len()
            );
            for line in text.lines() {
                serde_json::from_str::<serde_json::Value>(line).expect("every line is JSON");
            }
        }
    }

    #[test]
    fn values_cannot_forge_extra_lines() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut logger =
            JsonLogger::open(LogConfig::in_data_dir(td.path(), 1 << 20, 1)).expect("open");
        logger.log(
            Level::Error,
            "dispatch.error",
            &[("reason", FieldValue::Text("boom\n{\"event\":\"forged\"}\r"))],
        );
        let text = std::fs::read_to_string(logger.path()).expect("read");
        assert_eq!(
            text.lines().count(),
            1,
            "one record, no forged line: {text}"
        );
        let value: serde_json::Value = serde_json::from_str(text.trim()).expect("json");
        assert!(value["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("boom"));
    }
}
