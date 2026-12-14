use ember::daemon::client::{ClientError, ControlClient};
use ember::daemon::control::ControlConfig;
use ember::daemon::lock::{InstanceLock, LockError};
use ember::daemon::protocol::{self, Request, RequestEnvelope, Response, MAX_REQUEST_BYTES};
use ember::daemon::workflow_defs::{execute, WorkflowDefsError, WorkflowDefsRequest};
use ember::store::{Db, SqliteStoreError};
use ember::workflow::interchange::{WorkflowFormat, MAX_DOCUMENT_BYTES};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use thiserror::Error;

const USAGE: &str = "usage: ember workflow defs <list|show ID VERSION|import FILE|export ID VERSION|validate ID VERSION|publish ID VERSION|archive ID VERSION> [--format json|yaml]";

#[derive(Debug, Error)]
enum CliError {
    #[error("{0}")]
    Arguments(&'static str),
    #[error("cannot read the workflow definition file")]
    Read,
    #[error("workflow definition is not UTF-8")]
    Utf8,
    #[error("workflow definition exceeds the {MAX_DOCUMENT_BYTES}-byte input limit")]
    DocumentLimit,
    #[error("workflow definition request exceeds the {MAX_REQUEST_BYTES}-byte control limit")]
    RequestLimit,
    #[error("cannot start the workflow control client runtime")]
    Runtime,
    #[error("cannot write the workflow definition output")]
    Output,
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error(transparent)]
    Workflow(#[from] WorkflowDefsError),
}

pub(super) fn run(args: &[String], data_dir: &Path, db_path: &Path) -> i32 {
    if matches!(args, [help] if help == "--help" || help == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let result = parse(args)
        .and_then(|request| dispatch(request, data_dir, db_path))
        .and_then(|output| {
            io::stdout()
                .lock()
                .write_all(output.as_bytes())
                .map_err(|_| CliError::Output)
        });
    match result {
        Ok(()) => 0,
        Err(CliError::Arguments(message)) => {
            eprintln!("workflow defs: {message}\n{USAGE}");
            2
        }
        Err(error) => {
            eprintln!("workflow defs: {error}");
            1
        }
    }
}

fn parse(args: &[String]) -> Result<WorkflowDefsRequest, CliError> {
    use WorkflowDefsRequest::{Archive, Export, Import, List, Publish, Show, Validate};
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list"] => Ok(List),
        ["show", def_id, version] => Ok(Show {
            def_id: (*def_id).to_owned(),
            version: parse_version(version)?,
        }),
        ["validate", def_id, version] => Ok(Validate {
            def_id: (*def_id).to_owned(),
            version: parse_version(version)?,
        }),
        ["publish", def_id, version] => Ok(Publish {
            def_id: (*def_id).to_owned(),
            version: parse_version(version)?,
        }),
        ["archive", def_id, version] => Ok(Archive {
            def_id: (*def_id).to_owned(),
            version: parse_version(version)?,
        }),
        ["export", def_id, version, rest @ ..] => Ok(Export {
            def_id: (*def_id).to_owned(),
            version: parse_version(version)?,
            format: optional_format(rest, WorkflowFormat::Json)?,
        }),
        ["import", file, rest @ ..] if !file.starts_with("--") => {
            let inferred = match Path::new(file)
                .extension()
                .and_then(std::ffi::OsStr::to_str)
            {
                Some("yaml" | "yml") => WorkflowFormat::Yaml,
                _ => WorkflowFormat::Json,
            };
            let format = optional_format(rest, inferred)?;
            let content = read_document(file)?;
            Ok(Import { content, format })
        }
        _ => Err(CliError::Arguments("invalid workflow definition arguments")),
    }
}

fn parse_version(text: &str) -> Result<i64, CliError> {
    text.parse::<i64>()
        .ok()
        .filter(|version| *version > 0)
        .ok_or(CliError::Arguments("version must be a positive integer"))
}

fn optional_format(args: &[&str], default: WorkflowFormat) -> Result<WorkflowFormat, CliError> {
    match args {
        [] => Ok(default),
        ["--format", "json"] => Ok(WorkflowFormat::Json),
        ["--format", "yaml"] => Ok(WorkflowFormat::Yaml),
        _ => Err(CliError::Arguments("format must be json or yaml")),
    }
}

fn read_document(file: &str) -> Result<String, CliError> {
    let mut bytes = Vec::new();
    let limit = (MAX_DOCUMENT_BYTES + 1) as u64;
    if file == "-" {
        io::stdin().lock().take(limit).read_to_end(&mut bytes)
    } else {
        File::open(file).and_then(|file| file.take(limit).read_to_end(&mut bytes))
    }
    .map_err(|_| CliError::Read)?;
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(CliError::DocumentLimit);
    }
    String::from_utf8(bytes).map_err(|_| CliError::Utf8)
}

fn dispatch(
    request: WorkflowDefsRequest,
    data_dir: &Path,
    db_path: &Path,
) -> Result<String, CliError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| CliError::Runtime)?;
    let socket = ControlConfig::resolve(data_dir).socket_path;
    match runtime.block_on(ControlClient::connect(&socket)) {
        Ok(client) => runtime.block_on(connected(client, request)),
        Err(ClientError::NotRunning) => {
            // Hold the same lock a daemon must take before opening its database.
            // A daemon starting after our socket probe therefore cannot race a write.
            let _lock = InstanceLock::acquire(data_dir, std::process::id())?;
            let db = Db::open(db_path)?;
            Ok(execute(&db, &request)?)
        }
        Err(error) => Err(error.into()),
    }
}

async fn connected(
    mut client: ControlClient,
    request: WorkflowDefsRequest,
) -> Result<String, CliError> {
    let id = uuid::Uuid::new_v4().to_string();
    let envelope = RequestEnvelope::new(&id, Request::WorkflowDefs { request });
    let line = protocol::to_line(&envelope).map_err(|_| ClientError::Protocol)?;
    if line.len() - 1 > MAX_REQUEST_BYTES {
        return Err(CliError::RequestLimit);
    }
    client.send(&envelope).await?;
    let reply = client.read_frame().await?;
    if reply.id != id {
        return Err(ClientError::Protocol.into());
    }
    match reply.body {
        Response::Reply {
            result: serde_json::Value::String(output),
        } => Ok(output),
        Response::Error { code, message } => Err(ClientError::Daemon { code, message }.into()),
        _ => Err(ClientError::Protocol.into()),
    }
}
