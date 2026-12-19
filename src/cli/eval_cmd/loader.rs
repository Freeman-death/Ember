//! Offline manifests are data. Pin each directory and consume only the bytes verified.
use cap_std::fs::Dir;
use serde::{de::DeserializeOwned, Deserialize};
use serde_saphyr::{budget, options, MergeKeyPolicy, NonFiniteFloatPolicy};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use thiserror::Error;

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::OpenOptions;
use ember::workflow::def::NodeConfig;
use ember::workflow::interchange::{decode_document, WorkflowFormat};
use serde_json::Value;

#[derive(Debug, Error)]
pub(super) enum Error {
    #[error("cannot open a confined offline fixture")]
    File(#[from] std::io::Error),
    #[error("invalid offline manifest or verifier")]
    Invalid,
    #[error("offline fixture checksum error (SHA-256 mismatch)")]
    Digest,
    #[error("unsupported offline workflow")]
    Workflow,
}

pub(super) struct Task {
    pub(super) id: String,
    pub(super) workflow: String,
    pub(super) expected: Value,
    pub(super) input: Value,
    pub(super) mode: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    version: u8,
    tasks: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    id: String,
    domain: String,
    tags: Vec<String>,
    n: u8,
    mode: String,
    input: Value,
    workflow_sha256: String,
    expected_sha256: String,
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn read(dir: &Dir, name: &str) -> Result<String, Error> {
    if name.is_empty() || name.contains(['/', '\\']) || matches!(name, "." | "..") {
        return Err(Error::Invalid);
    }
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &opts)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::Invalid);
    }
    const LIMIT: u64 = 65536;
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() > LIMIT as usize {
        return Err(Error::Invalid);
    }
    Ok(text)
}

fn checked(dir: &Dir, name: &str, expected: &str) -> Result<String, Error> {
    let bytes = read(dir, name)?;
    if format!("{:x}", Sha256::digest(bytes.as_bytes())) != expected {
        return Err(Error::Digest);
    }
    Ok(bytes)
}

fn yaml<T: DeserializeOwned>(text: &str) -> Result<T, Error> {
    serde_saphyr::from_str_with_options(
        text,
        options! {
            merge_keys:MergeKeyPolicy::AsOrdinary,
            reject_unsupported_tags:true,
            strict_booleans:true,
            non_finite_float_policy:NonFiniteFloatPolicy::Strict,
            budget:budget!{max_depth:32,max_documents:1,max_aliases:0,max_anchors:0,},
        },
    )
    .map_err(|_| Error::Invalid)
}

fn check_workflow(id: &str, text: &str) -> Result<(), Error> {
    let doc =
        decode_document(text.as_bytes(), WorkflowFormat::Json).map_err(|_| Error::Workflow)?;
    // Notify is an in-process event in T03. Do not extend this list to
    // providers, commands, or any outbound notification adapters.
    if doc.version != 1
        || doc.def_id != id
        || doc.draft.graph.nodes.iter().any(|node| {
            !matches!(
                node.config,
                NodeConfig::Start(_)
                    | NodeConfig::Condition(_)
                    | NodeConfig::Gate(_)
                    | NodeConfig::Notify(_)
                    | NodeConfig::End(_)
            )
        })
    {
        return Err(Error::Workflow);
    }
    struct Offline;
    impl ember::workflow::validate::RoleCatalog for Offline {
        fn contains_role(&self, _: &str) -> bool {
            false
        }
    }
    ember::workflow::validate::validate(&doc.draft.graph, &Offline).map_err(|_| Error::Workflow)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    status: String,
    nodes: Vec<ExpectedNode>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ExpectedNode {
    node_key: String,
    attempt: u32,
    status: String,
    port: Value,
}

fn parse_expected(text: &str) -> Result<Value, Error> {
    let expected: Expected = serde_json::from_str(text).map_err(|_| Error::Invalid)?;
    let mut seen = BTreeSet::new();
    if !matches!(
        expected.status.as_str(),
        "succeeded" | "escalated" | "failed" | "paused"
    ) || expected.nodes.is_empty()
        || expected.nodes.iter().any(|n| {
            n.node_key.is_empty()
                || n.attempt == 0
                || !seen.insert((&n.node_key, n.attempt))
                || !matches!(
                    n.status.as_str(),
                    "ready" | "succeeded" | "failed" | "skipped"
                )
                || !(n.port.is_string() || n.port.is_null())
        })
    {
        return Err(Error::Invalid);
    }
    serde_json::to_value(&expected).map_err(|_| Error::Invalid)
}

fn task(tasks: &Dir, id: &str) -> Result<Task, Error> {
    let dir = tasks.open_dir_nofollow(id)?;
    let m: Manifest = yaml(&read(&dir, "task.yaml")?)?;
    if m.version != 1
        || m.id != id
        || m.domain != "workflow"
        || m.n != 1
        || !m.input.is_object()
        || !matches!(m.mode.as_str(), "auto" | "step")
        || !m.tags.iter().any(|t| t == "offline")
        || m.tags.iter().any(|t| !valid_id(t) || t == "live")
    {
        return Err(Error::Invalid);
    }
    let workflow = checked(
        &dir.open_dir_nofollow("fixture")?,
        "workflow.json",
        &m.workflow_sha256,
    )?;
    check_workflow(id, &workflow)?;
    let verifier = checked(
        &dir.open_dir_nofollow("verify")?,
        "expected.json",
        &m.expected_sha256,
    )?;
    let expected = parse_expected(&verifier)?;
    Ok(Task {
        id: m.id,
        workflow,
        expected,
        input: m.input,
        mode: m.mode,
    })
}

pub(super) fn load() -> Result<Vec<Task>, Error> {
    let cwd = Dir::open_ambient_dir(".", cap_std::ambient_authority())?;
    let root = cwd.open_dir_nofollow("evals")?;
    let suite: Suite = yaml(&read(&root.open_dir_nofollow("suites")?, "offline.yaml")?)?;
    let mut seen = BTreeSet::new();
    if suite.version != 1
        || !(1..=64).contains(&suite.tasks.len())
        || suite
            .tasks
            .iter()
            .any(|id| !valid_id(id) || !seen.insert(id))
    {
        return Err(Error::Invalid);
    }
    let tasks = root.open_dir_nofollow("tasks")?;
    suite.tasks.iter().map(|id| task(&tasks, id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_suite_loads_and_rejects_live_nodes() {
        assert_eq!(load().unwrap().len(), 5);
        let fixture = include_str!("../../../evals/tasks/gate/fixture/workflow.json");
        let mut live: Value = serde_json::from_str(fixture).unwrap();
        live["nodes"][1]["kind"] = "agent".into();
        live["nodes"][1]["config"] = serde_json::json!({"role":"qa"});
        let text = live.to_string();
        assert!(decode_document(text.as_bytes(), WorkflowFormat::Json).is_ok());
        assert!(check_workflow("gate", &text).is_err());
        assert!(
            check_workflow("gate", &fixture.replace("\"version\": 1", "\"version\": 2")).is_err()
        );
    }
    #[test]
    fn rejects_duplicate_and_unconfined_task_ids() {
        for name in ["", ".", "..", "../x", "a/b", "/tmp", "a\\b", "x\n"] {
            assert!(!valid_id(name));
        }
        assert!(valid_id("routing-01"));
    }

    #[test]
    fn rejects_unknown_verifier_fields_and_unsettled_states() {
        let text = include_str!("../../../evals/tasks/gate/verify/expected.json");
        assert!(parse_expected(text).is_ok());
        assert!(parse_expected(&text.replacen("failed", "running", 1)).is_err());
        assert!(parse_expected(&text.replacen("{", r#"{"extra":0,"#, 1)).is_err());
        assert!(
            parse_expected(&text.replacen(r#""attempt":"#, r#""extra":0,"attempt":"#, 1)).is_err()
        );
    }

    #[test]
    fn digest_covers_exact_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"abc"));
        dir.write("file", b"abc").unwrap();
        assert_eq!(checked(&dir, "file", &hash).unwrap(), "abc");
        dir.write("file", b"abc\n").unwrap();
        assert!(checked(&dir, "file", &hash).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_even_with_correct_digest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        dir.write("data", b"abc").unwrap();
        std::os::unix::fs::symlink("data", temp.path().join("alias")).unwrap();
        let hash = format!("{:x}", Sha256::digest(b"abc"));
        assert!(checked(&dir, "alias", &hash).is_err());
    }
}
