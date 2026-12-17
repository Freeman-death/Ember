use ember::config::{resolve_data_dir, resolve_db_path};
use ember::store::{Db, SqliteStoreError};
use std::io::Read;

const USAGE: &str = "usage: ember profile list | use <id>
  ember profile create <id> --prompt-file FILE [--name NAME] [--worker-preamble-file FILE]
  ember profile edit <id> [--name NAME] [--prompt-file FILE] [--worker-preamble-file FILE]
Supply at least one field to edit. Use nonblank UTF-8 files up to 64 KiB each.
Creation defaults the name to the ID and copies the default worker preamble.";

#[derive(Default)]
struct Fields<'a> {
    name: Option<&'a str>,
    prompt: Option<&'a str>,
    worker: Option<&'a str>,
}

fn fields(args: &[String]) -> Option<Fields<'_>> {
    let mut result = Fields::default();
    let (pairs, remainder) = args.as_chunks::<2>();
    for [flag, value] in pairs {
        let value = value.as_str();
        if value.trim().is_empty() || value.starts_with("--") {
            return None;
        }
        let field = match flag.as_str() {
            "--name" => &mut result.name,
            "--prompt-file" => &mut result.prompt,
            "--worker-preamble-file" => &mut result.worker,
            _ => return None,
        };
        if field.replace(value).is_some() {
            return None;
        }
    }
    remainder.is_empty().then_some(result)
}

fn read_prompt(path: &str) -> Result<String, &'static str> {
    const LIMIT: u64 = 64 * 1024;
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(LIMIT + 1).read_to_string(&mut text))
        .map_err(|_| "cannot read UTF-8 prompt file")?;
    if text.len() > LIMIT as usize || text.trim().is_empty() || text.contains('\0') {
        return Err("prompt must be nonblank, NUL-free and at most 64 KiB");
    }
    Ok(text)
}

enum Command<'a> {
    List,
    Use(&'a str),
    Create(&'a str, Fields<'a>),
    Edit(&'a str, Fields<'a>),
}

pub(crate) fn run(args: &[String]) -> i32 {
    let command = match args {
        [arg] if arg == "list" => Command::List,
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{USAGE}");
            return 0;
        }
        [arg, id] if arg == "use" && !id.is_empty() => Command::Use(id),
        [action, id, args @ ..] if !id.trim().is_empty() && !args.is_empty() => {
            let Some(fields) = fields(args) else {
                eprintln!("{USAGE}");
                return 2;
            };
            match action.as_str() {
                "create"
                    if fields.prompt.is_some()
                        && !id.starts_with('-')
                        && !id.contains(char::is_control) =>
                {
                    Command::Create(id, fields)
                }
                "edit" => Command::Edit(id, fields),
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let data_dir = resolve_data_dir();
    let db_path = resolve_db_path(&data_dir);
    #[cfg(feature = "security")]
    if let Err(error) = ember::security::assert_mode_separation(
        &data_dir,
        &db_path,
        &ember::security::SecurityConfig::resolve(),
    ) {
        eprintln!(
            "profile: cannot open db: mode separation violated code={} next: {}",
            error.code(),
            error.next_action()
        );
        return 1;
    }
    if let Err(error) = execute(&db_path, &command) {
        eprintln!("profile: {error}");
        return 1;
    }
    0
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error("{0}")]
    Input(&'static str),
}

fn execute(path: &std::path::Path, command: &Command<'_>) -> Result<(), Error> {
    let db = Db::open(path)?;
    match command {
        Command::List => {
            for (id, selected) in db.list_agent_profiles()? {
                let marker = if selected { "*" } else { " " };
                println!("{marker} {}", id.escape_debug());
            }
        }
        Command::Create(id, fields) | Command::Edit(id, fields) => {
            let prompt = fields
                .prompt
                .map(read_prompt)
                .transpose()
                .map_err(Error::Input)?;
            let worker = fields
                .worker
                .map(read_prompt)
                .transpose()
                .map_err(Error::Input)?;
            if matches!(command, Command::Create(..)) {
                let text = prompt.as_deref().ok_or(Error::Input(USAGE))?;
                db.create_agent_profile(id, fields.name.unwrap_or(id), text, worker.as_deref())?;
                println!("Created profile {}.", id.escape_debug());
            } else {
                db.edit_agent_profile(id, fields.name, prompt.as_deref(), worker.as_deref())?;
                println!("Updated profile {}.", id.escape_debug());
            }
        }
        Command::Use(id) => {
            db.select_agent_profile(id)?;
            println!("Selected {} for new agent sessions.", id.escape_debug());
        }
    }
    Ok(())
}
