//! Definition operations shared by the owner-only control socket and offline CLI.

use crate::store::workflow_defs::WorkflowLifecycleError;
use crate::store::{Db, SqliteStoreError};
use crate::workflow::def::VersionStatus;
use crate::workflow::interchange::{
    decode_document, encode_document, InterchangeError, WorkflowFormat,
};
use crate::workflow::validate::{validate, RoleCatalog, ValidationError};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use std::collections::BTreeSet;
use thiserror::Error;

use super::protocol::{ErrorCode, ResponseEnvelope};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowDefsRequest {
    List,
    Show {
        def_id: String,
        version: i64,
    },
    Import {
        content: String,
        format: WorkflowFormat,
    },
    Export {
        def_id: String,
        version: i64,
        format: WorkflowFormat,
    },
    Validate {
        def_id: String,
        version: i64,
    },
    Publish {
        def_id: String,
        version: i64,
    },
    Archive {
        def_id: String,
        version: i64,
    },
}

#[derive(Debug, Error)]
pub enum WorkflowDefsError {
    #[error(transparent)]
    Store(#[from] SqliteStoreError),
    #[error(transparent)]
    Lifecycle(#[from] WorkflowLifecycleError),
    #[error(transparent)]
    Interchange(#[from] InterchangeError),
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error("version must be a positive integer")]
    InvalidVersion,
    #[error("cannot encode the workflow definition reply")]
    ReplyEncoding,
}

impl WorkflowDefsError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Store(_)
            | Self::Lifecycle(WorkflowLifecycleError::Store(_))
            | Self::ReplyEncoding => ErrorCode::Internal,
            Self::Interchange(InterchangeError::TooLarge) => ErrorCode::PayloadTooLarge,
            _ => ErrorCode::BadRequest,
        }
    }
}

pub(super) async fn reply(db: Db, request: WorkflowDefsRequest, id: &str) -> ResponseEnvelope {
    match tokio::task::spawn_blocking(move || execute(&db, &request)).await {
        Ok(Ok(output)) => ResponseEnvelope::reply(id, Value::String(output)),
        Ok(Err(error)) => ResponseEnvelope::error(id, error.code(), error.to_string()),
        Err(_) => {
            ResponseEnvelope::error(id, ErrorCode::Internal, "workflow definition task failed")
        }
    }
}

#[derive(Serialize)]
struct ShowReply<'a> {
    checksum: Option<&'a str>,
    document: &'a RawValue,
    status: VersionStatus,
}

struct ActiveRoles(BTreeSet<String>);
impl ActiveRoles {
    fn load(db: &Db) -> Result<Self, SqliteStoreError> {
        Ok(Self(
            db.active_role_versions()?
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| name != "main")
                .collect(),
        ))
    }
}
impl RoleCatalog for ActiveRoles {
    fn contains_role(&self, role: &str) -> bool {
        self.0.contains(role)
    }
}

/// Execute one typed definition command. Returns the exact CLI output bytes
/// as UTF-8, including the final newline.
pub fn execute(db: &Db, request: &WorkflowDefsRequest) -> Result<String, WorkflowDefsError> {
    use WorkflowDefsRequest::{Archive, Export, Import, List, Publish, Show, Validate};

    let version = match request {
        Show { version, .. }
        | Export { version, .. }
        | Validate { version, .. }
        | Publish { version, .. }
        | Archive { version, .. } => Some(*version),
        List | Import { .. } => None,
    };
    if version.is_some_and(|version| version <= 0) {
        return Err(WorkflowDefsError::InvalidVersion);
    }
    match request {
        List => {
            let versions: Vec<_> = db.list_workflow_def_versions()?.into_iter().map(|row| {
                json!({"def_id": row.def_id, "version": row.version, "status": row.status, "checksum": row.checksum})
            }).collect();
            json_line(&versions)
        }
        Show { def_id, version } => {
            let snapshot = db.load_workflow_definition(def_id, *version)?;
            let bytes = encode_document(&snapshot, WorkflowFormat::Json)?;
            let document: &RawValue =
                serde_json::from_slice(&bytes).map_err(|_| WorkflowDefsError::ReplyEncoding)?;
            json_line(&ShowReply {
                checksum: snapshot.version.checksum.as_deref(),
                document,
                status: snapshot.version.status,
            })
        }
        Import { content, format } => {
            let document = decode_document(content.as_bytes(), *format)?;
            let version = db.import_workflow_definition(&document)?;
            version_line(&version)
        }
        Export {
            def_id,
            version,
            format,
        } => {
            let snapshot = db.load_workflow_definition(def_id, *version)?;
            let bytes = encode_document(&snapshot, *format)?;
            String::from_utf8(bytes).map_err(|_| WorkflowDefsError::ReplyEncoding)
        }
        Validate { def_id, version } => {
            let snapshot = db.load_workflow_definition(def_id, *version)?;
            validate(&snapshot.graph, &ActiveRoles::load(db)?)?;
            json_line(&json!({"def_id": def_id, "version": version, "valid": true}))
        }
        Publish { def_id, version } => {
            let version =
                db.publish_workflow_definition(def_id, *version, &ActiveRoles::load(db)?.0)?;
            version_line(&version)
        }
        Archive { def_id, version } => {
            let version = db.archive_workflow_definition(def_id, *version)?;
            version_line(&version)
        }
    }
}

fn version_line(
    version: &crate::workflow::def::WorkflowVersion,
) -> Result<String, WorkflowDefsError> {
    json_line(
        &json!({"def_id": version.def_id, "version": version.version,
        "status": version.status, "checksum": version.checksum}),
    )
}

fn json_line(value: &impl Serialize) -> Result<String, WorkflowDefsError> {
    let mut line = serde_json::to_string(value).map_err(|_| WorkflowDefsError::ReplyEncoding)?;
    line.push('\n');
    Ok(line)
}
