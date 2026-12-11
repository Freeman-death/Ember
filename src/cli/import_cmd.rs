//! `ember import hermes [--skills] [--env]` — explicit one-time import
//! from the Hermes home into Ember-native config (T17 D2).
//!
//! This is the only CLI path that reads the Hermes home. With neither
//! flag, both skills and env are imported. The API key is never printed.

use std::path::Path;

use ember::config::{ember_env_file, home_dir};
use ember::import_hermes::{import_hermes, EnvImportOutcome};

pub(crate) fn print_import_help() {
    println!("Usage: ember import hermes [--skills] [--env]");
    println!();
    println!("Copies Hermes skills into the Ember skills dir and offers to copy");
    println!("the OpenRouter API key into ~/.config/ember/.env (mode 0600).");
    println!("With neither flag, both are imported. The key is never printed.");
    println!("  --skills   import skills only");
    println!("  --env      import the API key only");
}

struct ImportFlags {
    skills: bool,
    env: bool,
    help: bool,
}

fn parse_import_flags(args: &[String]) -> Result<ImportFlags, String> {
    let mut skills = false;
    let mut env = false;
    let mut help = false;
    for arg in args {
        match arg.as_str() {
            "--skills" => skills = true,
            "--env" => env = true,
            "-h" | "--help" | "help" => help = true,
            other => return Err(format!("unknown argument for `import hermes`: {other}")),
        }
    }
    if !skills && !env {
        skills = true;
        env = true;
    }
    Ok(ImportFlags { skills, env, help })
}

pub(crate) fn run_import_cli(args: &[String]) -> i32 {
    if args.first().map(|s| s.as_str()) != Some("hermes") {
        eprintln!("Usage: ember import hermes [--skills] [--env]");
        return 2;
    }
    let flags = match parse_import_flags(&args[1..]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            print_import_help();
            return 2;
        }
    };
    if flags.help {
        print_import_help();
        return 0;
    }
    run_import_cli_inner(&home_dir(), flags.skills, flags.env)
}

fn run_import_cli_inner(home: &Path, skills: bool, env: bool) -> i32 {
    let skills_dir = resolve_user_skills_dir_from_home(home);
    let env_dest = ember_env_file(home);
    let report = match import_hermes(home, &skills_dir, &env_dest, skills, env) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ember import hermes: failed: {e}");
            return 1;
        }
    };
    if let Some(skills_report) = &report.skills {
        for name in &skills_report.imported {
            println!("imported skill: {name}");
        }
        for name in &skills_report.skipped_existing {
            println!("skipped skill (already present): {name}");
        }
        println!(
            "skills: {} imported, {} skipped -> {}",
            skills_report.imported.len(),
            skills_report.skipped_existing.len(),
            skills_dir.display()
        );
        if !skills_report.imported.is_empty() {
            println!(
                "  source hashes recorded in {}",
                skills_report.manifest_path.display()
            );
        }
    }
    if let Some(outcome) = report.env {
        match outcome {
            EnvImportOutcome::Imported => {
                println!(
                    "env: OpenRouter key copied to {} (mode 0600)",
                    env_dest.display()
                );
            }
            EnvImportOutcome::AlreadyPresent => {
                println!(
                    "env: {} already contains a key; left unchanged",
                    env_dest.display()
                );
            }
            EnvImportOutcome::NotFound => {
                println!("env: no OpenRouter key found in ~/.hermes/*.env; nothing copied");
            }
        }
    }
    0
}

/// Skills destination following the normal resolution rules, but based
/// on an explicit home (so `EMBER_USER_SKILLS_DIR` still wins).
fn resolve_user_skills_dir_from_home(home: &Path) -> std::path::PathBuf {
    ember::config::resolve_user_skills_dir_from(
        home,
        std::env::var("EMBER_USER_SKILLS_DIR").ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_import_flags_defaults_to_both() {
        let flags = parse_import_flags(&args(&[])).unwrap();
        assert!(flags.skills && flags.env && !flags.help);
        let flags = parse_import_flags(&args(&["--skills"])).unwrap();
        assert!(flags.skills && !flags.env);
        let flags = parse_import_flags(&args(&["--env"])).unwrap();
        assert!(!flags.skills && flags.env);
        let flags = parse_import_flags(&args(&["--skills", "--env"])).unwrap();
        assert!(flags.skills && flags.env);
        assert!(parse_import_flags(&args(&["--bogus"])).is_err());
        assert!(parse_import_flags(&args(&["extra"])).is_err());
    }

    #[test]
    fn import_cli_rejects_missing_or_wrong_subcommand() {
        assert_eq!(run_import_cli(&args(&[])), 2);
        assert_eq!(run_import_cli(&args(&["nothing"])), 2);
        assert_eq!(run_import_cli(&args(&["hermes", "--bogus"])), 2);
    }
}
