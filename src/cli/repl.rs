use ember::agent::Session;

use super::once::print_stats;
use super::VERSION;

pub(crate) async fn run_repl(session: &mut Session) -> i32 {
    use rustyline::error::ReadlineError;
    use rustyline::DefaultEditor;

    // Resume anything pending from a previous process before prompting.
    match session.resume_pending_jobs().await {
        Ok(Some(stats)) => {
            println!();
            print_stats("resumed", &stats);
        }
        Ok(None) => {}
        Err(e) => eprintln!("[resume] warning: {e}"),
    }

    let sel = session.current_selection();
    println!(
        "Ember {VERSION} — workspace {}",
        session.config.workspace.display()
    );
    println!(
        "model: {}/{}  ·  thread: {}",
        sel.provider_id,
        sel.model_id.clone().unwrap_or_else(|| "<default>".into()),
        session.thread_id()
    );
    println!("Type a message, or /help for commands. Ctrl-C/Ctrl-D exits.\n");

    let mut rl: DefaultEditor = match DefaultEditor::new() {
        Ok(ed) => ed,
        Err(e) => {
            eprintln!("failed to initialise line editor: {e}");
            return 2;
        }
    };
    let hist = session.config.data_dir.join("history.txt");
    let _ = rl.load_history(&hist);

    loop {
        let line = match rl.readline("ember› ") {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) | Err(ReadlineError::Eof) => {
                println!();
                break;
            }
            Err(e) => {
                eprintln!("input error: {e}");
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let _ = rl.add_history_entry(line.as_str());
        let _ = rl.save_history(&hist);
        match trimmed {
            "/exit" | "/quit" => break,
            "/help" => {
                println!("/model   pick provider, then model (arrow keys)");
                println!("/status  show provider/model, thread, pending jobs");
                println!("/tools   list tools and permission mode");
                println!("/stop <thread_id>  stop a child worker thread");
                println!("/skills   list discovered skills (frontmatter only)");
                println!("/skill <name>  activate a skill for this thread (next resolve)");
                println!("/purge <thread_id>  tombstone-delete a thread's messages/memory");
                println!("/new     start a new thread (old history stays in the database)");
                println!("/exit    quit");
                continue;
            }
            "/status" => {
                let s = session.current_selection();
                let pending = session
                    .db
                    .pending_jobs_for_thread(&session.thread_id())
                    .unwrap_or_default();
                println!("provider: {}", s.provider_id);
                println!(
                    "model: {}",
                    s.model_id.as_deref().unwrap_or("<first catalog entry>")
                );
                println!("thread: {}", session.thread_id());
                println!("workspace: {}", session.config.workspace.display());
                println!("pending_jobs: {}", pending.len());
                continue;
            }
            "/tools" => {
                // TOOL_NAMES lists Ember-provided tools only; the six
                // upstream built-ins are appended by the runtime on top.
                println!(
                    "tools: {}, {}",
                    ember::tools::TOOL_NAMES.join(", "),
                    [
                        "spawn_thread",
                        "report_to_parent",
                        "close_thread",
                        "send_message_to_child",
                        "cancel_subscription",
                        "sleep_until_event_or_input",
                    ]
                    .join(", ")
                );
                println!("permission_mode: {} (read/list/search auto; write/edit/shell/run_delayed_job need approval unless allow)", session.config.permission_mode);
                continue;
            }
            "/model" => {
                session.pick_model_interactive().await;
                continue;
            }
            "/new" => {
                // New thread: clear saved id; next session launch picks it up.
                // For this process, safest is to tell the user to restart —
                // Infinity thread handles are bound to the launching system,
                // and swapping mid-process needs a relaunch flow (v2).
                session.config.update_settings(|s| s.thread_id = None);
                println!("Saved thread cleared. Restart Ember to start a fresh thread (history remains in the database).");
                continue;
            }
            _ if trimmed == "/stop" || trimmed.starts_with("/stop ") => {
                let target = trimmed["/stop".len()..].trim();
                if target.is_empty() {
                    println!("usage: /stop <thread_id>");
                } else {
                    match session
                        .stop_child(target, "stopped by user via /stop")
                        .await
                    {
                        Ok(true) => println!("stopped child {target}"),
                        Ok(false) => println!("child {target} was already closed"),
                        Err(e) => println!("failed to stop child {target}: {e}"),
                    }
                }
                continue;
            }
            "/skills" => {
                match session.refresh_skill_registry() {
                    Ok(_) => match session.db.list_skills() {
                        Ok(skills) if skills.is_empty() => println!("no skills discovered"),
                        Ok(skills) => {
                            for s in &skills {
                                println!("{}: {} ({})", s.name, s.description, s.path);
                            }
                        }
                        Err(e) => println!("failed to list skills: {e}"),
                    },
                    Err(e) => println!("skill discovery failed: {e}"),
                }
                continue;
            }
            _ if trimmed.starts_with("/skill ") => {
                let name = trimmed["/skill".len()..].trim();
                if name.is_empty() {
                    println!("usage: /skill <name>");
                } else {
                    match session.activate_skill_for_current_thread(name) {
                        Ok(true) => {
                            println!(
                                "skill {name} activated for this thread; applies from next resolve"
                            );
                        }
                        Ok(false) => println!("skill {name} is already active for this thread"),
                        Err(e) => println!("failed to activate skill {name}: {e}"),
                    }
                }
                continue;
            }
            _ if trimmed.starts_with("/purge ") => {
                let target = trimmed["/purge".len()..].trim();
                if target.is_empty() {
                    println!("usage: /purge <thread_id>");
                } else {
                    match session.purge_thread_scope(target) {
                        Ok(_) => println!("purged thread {target} (tombstoned; parent spawn resolution preserved)"),
                        Err(e) => println!("failed to purge thread {target}: {e}"),
                    }
                }
                continue;
            }
            _ if trimmed.starts_with('/') => {
                println!("Unknown command '{trimmed}'. Try /help.");
                continue;
            }
            _ => {}
        }
        match session.send_and_drive(trimmed).await {
            Ok(stats) => {
                print_stats("turn", &stats);
            }
            Err(e) => {
                eprintln!("turn failed: {e}");
            }
        }
        println!();
    }
    0
}
