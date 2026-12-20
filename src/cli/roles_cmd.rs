//! Owner-only versioned role management. Exports are round-trippable JSON.
use ember::config::{resolve_data_dir, resolve_db_path};
use ember::store::{AgentRoleRecord, Db, SqliteStoreError};
use serde_json::{json, Value};
use std::io::Read;

const USAGE: &str = "usage: ember roles list | show ROLE [VERSION] | export ROLE [VERSION]
  import FILE | edit ROLE FILE | diff ROLE VERSION VERSION";
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{USAGE}")]
    Args,
    #[error("role version not found")]
    Missing,
    #[error("expected a role JSON file up to 256 KiB")]
    File,
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error("invalid role JSON")]
    Json(#[from] serde_json::Error),
}

pub(crate) fn run(args: &[String]) -> i32 {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), ["--help" | "-h"]) {
        println!("{USAGE}");
        return 0;
    }
    let dir = resolve_data_dir();
    let path = resolve_db_path(&dir);
    #[cfg(feature = "security")]
    if ember::security::assert_mode_separation(
        &dir,
        &path,
        &ember::security::SecurityConfig::resolve(),
    )
    .is_err()
    {
        eprintln!("roles: mode separation violation");
        return 1;
    }
    match Db::open(&path)
        .map_err(Error::from)
        .and_then(|db| execute(&db, &args))
    {
        Ok(value) => {
            println!("{value}");
            0
        }
        Err(e) => {
            eprintln!("roles: {e}");
            if matches!(e, Error::Args) {
                2
            } else {
                1
            }
        }
    }
}
fn load(path: &str) -> Result<AgentRoleRecord, Error> {
    const MAX: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX + 1).read_to_end(&mut bytes))
        .map_err(|_| Error::File)?;
    if bytes.len() as u64 > MAX {
        return Err(Error::File);
    }
    Ok(serde_json::from_slice(&bytes)?)
}
fn pinned(db: &Db, name: &str, rev: &str) -> Result<Value, Error> {
    let version = rev.parse().map_err(|_| Error::Args)?;
    Ok(serde_json::to_value(
        db.get_agent_role(name, version)?.ok_or(Error::Missing)?,
    )?)
}
fn execute(db: &Db, args: &[&str]) -> Result<Value, Error> {
    match args {
        ["list"] => Ok(json!(db.active_role_versions()?)),
        ["show" | "export", name] => Ok(serde_json::to_value(
            db.active_agent_role(name)?.ok_or(Error::Missing)?,
        )?),
        ["show" | "export", name, rev] => pinned(db, name, rev),
        ["import", path] => Ok(serde_json::to_value(db.create_agent_role(&load(path)?)?)?),
        ["edit", name, path] => {
            let role = load(path)?;
            if role.role != *name {
                return Err(Error::Args);
            }
            Ok(serde_json::to_value(db.edit_agent_role(&role)?)?)
        }
        ["diff", name, v1, v2] => {
            let a = pinned(db, name, v1)?;
            let b = pinned(db, name, v2)?;
            let mut diff = json!({});
            for (key, before) in a.as_object().ok_or(Error::Missing)? {
                if *before != b[key] {
                    diff[key] = json!({"before":before,"after":b[key]});
                }
            }
            Ok(diff)
        }
        _ => Err(Error::Args),
    }
}
