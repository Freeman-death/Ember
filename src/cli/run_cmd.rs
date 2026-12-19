//! A single owner-socket request per command. Only the daemon touches run state.
use super::daemon_cmd::{cli_runtime, socket_path};
use ember::daemon::client::{ClientError, ControlClient};
use ember::daemon::protocol::{self, Request, RequestEnvelope, Response, MAX_REQUEST_BYTES};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use thiserror::Error;

const USAGE: &str = "usage: ember run <command> (requires ember daemon)
  approvals | decide REQUEST_ID allow|deny
  start DEF [--input FILE|JSON] [--mode auto|step]
  list | status ID | graph ID | logs ID NODE
  continue ID [NODE] [--branch-id BRANCH]
  rerun ID NODE [--branch-id BRANCH] [--prompt-file FILE] [--role-version N] [--model MODEL]
  skip ID NODE --port PORT [--branch-id BRANCH]
  mode ID auto|step
  pause ID | resume ID | cancel ID";

#[derive(Debug, Error)]
enum Error {
    #[error("invalid run arguments")]
    Args,
    #[error("cannot read UTF-8 input or prompt file")]
    Read,
    #[error("input must be JSON or a file containing JSON")]
    Input,
    #[error("request exceeds the {MAX_REQUEST_BYTES}-byte control limit")]
    Limit,
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("cannot write output")]
    Output,
}

pub(crate) fn run(args: &[String]) -> i32 {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), ["--help" | "-h"]) {
        println!("{USAGE}");
        return 0;
    }
    let rt = match cli_runtime() {
        Ok(rt) => rt,
        Err(code) => return code,
    };
    match parse(&args).and_then(|request| rt.block_on(dispatch(request))) {
        Ok(()) => 0,
        Err(Error::Args) => {
            eprintln!("{USAGE}");
            2
        }
        Err(e) => {
            eprintln!("ember run: {e}");
            1
        }
    }
}

async fn dispatch(request: Request) -> Result<(), Error> {
    let graph = matches!(request, Request::RunGraph { .. });
    let env = RequestEnvelope::new(uuid::Uuid::new_v4().to_string(), request);
    let line = protocol::to_line(&env).map_err(|_| ClientError::Protocol)?;
    if line.len() - 1 > MAX_REQUEST_BYTES {
        return Err(Error::Limit);
    }
    let mut client = ControlClient::connect(&socket_path()).await?;
    client.send(&env).await?;
    let reply = client.read_frame().await?;
    if reply.id != env.id {
        return Err(ClientError::Protocol.into());
    }
    let value = match reply.body {
        Response::Reply { result } => result,
        Response::Error { code, message } => {
            return Err(ClientError::Daemon { code, message }.into());
        }
        _ => return Err(ClientError::Protocol.into()),
    };
    let mut out = io::stdout().lock();
    if graph {
        let text = value["graph"]
            .as_str()
            .filter(|s| s.bytes().all(|b| matches!(b, b' '..=b'~' | b'\n')))
            .ok_or(ClientError::Protocol)?;
        writeln!(out, "{}", text.trim_end_matches('\n'))
    } else {
        writeln!(out, "{value}")
    }
    .map_err(|_| Error::Output)
}

fn read_file(path: &str) -> Result<String, Error> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_REQUEST_BYTES as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| Error::Read)?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(Error::Limit);
    }
    String::from_utf8(bytes).map_err(|_| Error::Read)
}

fn input(raw: &str) -> Result<Value, Error> {
    if raw.len() > MAX_REQUEST_BYTES {
        return Err(Error::Limit);
    }
    if let Ok(value) = serde_json::from_str(raw) {
        return Ok(value);
    }
    serde_json::from_str(&read_file(raw)?).map_err(|_| Error::Input)
}

fn mode(value: &str) -> Result<String, Error> {
    match value {
        "auto" | "step" => Ok(value.into()),
        _ => Err(Error::Args),
    }
}

fn positional(value: &str) -> Result<String, Error> {
    if value.is_empty() || value.starts_with("--") {
        Err(Error::Args)
    } else {
        Ok(value.into())
    }
}

fn options<'a>(
    mut args: &[&'a str],
    allowed: &[&str],
) -> Result<BTreeMap<&'a str, &'a str>, Error> {
    let mut result = BTreeMap::new();
    while let [key, value, rest @ ..] = args {
        if !allowed.contains(key)
            || value.starts_with("--")
            || (value.is_empty() && *key != "--port")
            || result.insert(*key, *value).is_some()
        {
            return Err(Error::Args);
        }
        args = rest;
    }
    if !args.is_empty() {
        return Err(Error::Args);
    }
    Ok(result)
}

fn parse(args: &[&str]) -> Result<Request, Error> {
    use Request::*;
    if args == ["approvals"] {
        return Ok(RunApprovals);
    }
    if let ["decide", id, decision @ ("allow" | "deny")] = args {
        return Ok(RunDecide {
            request_id: positional(id)?,
            allow: *decision == "allow",
        });
    }
    if args == ["list"] {
        return Ok(RunsList);
    }
    let [verb, id, rest @ ..] = args else {
        return Err(Error::Args);
    };
    let run_id = positional(id)?;
    match (*verb, rest) {
        ("start", args) => {
            let opts = options(args, &["--input", "--mode"])?;
            Ok(RunStart {
                def_id: run_id,
                mode: mode(opts.get("--mode").copied().unwrap_or("auto"))?,
                input: input(opts.get("--input").copied().unwrap_or("{}"))?,
            })
        }
        ("status", []) => Ok(RunStatus { run_id }),
        ("pause", []) => Ok(WorkflowPause { run_id }),
        ("resume", []) => Ok(WorkflowResume { run_id }),
        ("cancel", []) => Ok(RunCancel { run_id }),
        ("mode", [value]) => Ok(RunMode {
            run_id,
            mode: mode(value)?,
        }),
        ("graph", []) => Ok(RunGraph { run_id }),
        ("logs", [node]) => Ok(RunLogs {
            run_id,
            node_key: positional(node)?,
        }),
        ("continue", args) => {
            let (node_key, flags) = match args {
                [node, flags @ ..] if !node.starts_with("--") => (Some(positional(node)?), flags),
                _ => (None, args),
            };
            let opts = options(flags, &["--branch-id"])?;
            Ok(RunContinue {
                run_id,
                node_key,
                branch_id: opts.get("--branch-id").copied().map(String::from),
            })
        }
        ("skip", [node, flags @ ..]) => {
            let opts = options(flags, &["--branch-id", "--port"])?;
            Ok(RunSkip {
                run_id,
                node_key: positional(node)?,
                port: opts.get("--port").ok_or(Error::Args)?.to_string(),
                branch_id: opts.get("--branch-id").copied().map(String::from),
            })
        }
        ("rerun", [node, flags @ ..]) => rerun(run_id, node, flags),
        _ => Err(Error::Args),
    }
}

fn rerun(run_id: String, node: &str, flags: &[&str]) -> Result<Request, Error> {
    let opts = options(
        flags,
        &["--branch-id", "--role-version", "--prompt-file", "--model"],
    )?;
    let role_version = opts
        .get("--role-version")
        .map(|v| v.parse::<i64>().ok().filter(|n| *n > 0).ok_or(Error::Args))
        .transpose()?;
    let model_override = opts.get("--model").copied().map(String::from);
    if model_override
        .as_ref()
        .is_some_and(|id| id.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        return Err(Error::Args);
    }
    Ok(Request::RunRerun {
        run_id,
        node_key: positional(node)?,
        role_version,
        model_override,
        prompt_override: opts
            .get("--prompt-file")
            .map(|f| read_file(f))
            .transpose()?,
        branch_id: opts.get("--branch-id").copied().map(String::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_invalid_options_before_connecting() {
        for args in [
            &["start", "flow", "--mode", "fast"][..],
            &["start", "flow", "--input", "{}", "--input", "{}"],
            &["continue", "id", "--unknown", "node"],
            &["skip", "id", "node"],
            &["rerun", "id", "node", "--role-version", "0"],
            &["mode", "id", "step", "extra"],
            &["status", "--unknown"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn rerun_model_is_one_explicit_catalog_identifier() {
        assert!(
            matches!(parse(&["rerun","id","node","--model","catalog/alpha"]),Ok(Request::RunRerun{model_override:Some(model),..}) if model=="catalog/alpha")
        );
        assert!(parse(&["rerun", "id", "node", "--model", " "]).is_err());
    }

    #[test]
    fn end_skip_allows_an_explicit_empty_port() {
        assert!(matches!(
            parse(&["skip", "id", "finish", "--port", ""]),
            Ok(Request::RunSkip { port, .. }) if port.is_empty()
        ));
    }

    #[test]
    fn bounded_file_reads_preserve_prompt_text() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        std::fs::write(path, "prompt\n").unwrap();
        assert_eq!(read_file(path).unwrap(), "prompt\n");
        file.as_file()
            .set_len(MAX_REQUEST_BYTES as u64 + 1)
            .unwrap();
        assert!(read_file(path).is_err());
    }
}
