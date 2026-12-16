use ember::config::{resolve_data_dir, resolve_db_path};
use ember::store::{Db, SqliteStoreError};

enum Command<'a> {
    List,
    Use(&'a str),
}

pub(crate) fn run(args: &[String]) -> i32 {
    const USAGE: &str = "usage: ember profile list | use <id>";
    let command = match args {
        [arg] if arg == "list" => Command::List,
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{USAGE}");
            return 0;
        }
        [arg, id] if arg == "use" && !id.is_empty() => Command::Use(id),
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
    if let Err(error) = Db::open(&db_path).and_then(|db| run_command(&db, &command)) {
        eprintln!("profile: {error}");
        return 1;
    }
    0
}

fn run_command(db: &Db, command: &Command<'_>) -> Result<(), SqliteStoreError> {
    match command {
        Command::List => {
            for (id, selected) in db.list_agent_profiles()? {
                let marker = if selected { "*" } else { " " };
                println!("{marker} {}", id.escape_debug());
            }
        }
        Command::Use(id) => {
            db.select_agent_profile(id)?;
            println!("Selected {} for new agent sessions.", id.escape_debug());
        }
    }
    Ok(())
}
