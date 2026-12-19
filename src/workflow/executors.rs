//! Side-effect-free workflow executors. The store owns event publication.
use super::def::{ConditionExpression, NodeConfig};
use super::runner::{branches::reference, RouteError};
use crate::store::runs::{NodeRunRecord, NodeRunStatus};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

/// Inputs for one attempt, restricted to its pinned run and visible producers.
pub struct RunCtx<'a> {
    pub input: &'a Value,
    pub run_input: &'a Value,
    pub outputs: &'a BTreeMap<String, Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartOutcome {
    Completed {
        port: String,
        output: Value,
    },
    /// A later event must settle this attempt.
    Pending,
}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("workflow command failed or interrupted")]
    CommandFailed,
    #[error("unsupported workflow node: {0}")]
    Unsupported(&'static str),
    #[error("workflow attempt is not running")]
    NotRunning,
    #[error("condition reference is invalid")]
    InvalidReference,
    #[error("condition input is missing")]
    MissingInput,
}

#[async_trait]
pub trait NodeExecutor {
    fn kind(&self) -> &'static str;
    async fn start(
        &self,
        nr: &NodeRunRecord,
        ctx: &RunCtx<'_>,
    ) -> Result<StartOutcome, ExecutionError>;
}

#[async_trait]
impl NodeExecutor for NodeConfig {
    fn kind(&self) -> &'static str {
        self.kind().as_str()
    }

    async fn start(
        &self,
        nr: &NodeRunRecord,
        ctx: &RunCtx<'_>,
    ) -> Result<StartOutcome, ExecutionError> {
        if nr.status != NodeRunStatus::Running {
            return Err(ExecutionError::NotRunning);
        }
        let (port, output) = match self {
            Self::Start(_) | Self::Notify(_) => ("ok".to_owned(), ctx.input.clone()),
            Self::End(_) => (String::new(), ctx.input.clone()),
            Self::Condition(cfg) => {
                let value = evaluate(&cfg.expression, ctx)?;
                (value.to_string(), Value::Bool(value))
            }
            _ => return Err(ExecutionError::Unsupported(NodeExecutor::kind(self))),
        };
        Ok(StartOutcome::Completed { port, output })
    }
}

impl ConditionExpression {
    pub(crate) fn left(&self) -> &str {
        match self {
            Self::Equal { left, .. }
            | Self::NotEqual { left, .. }
            | Self::In { left, .. }
            | Self::Exists { left } => left,
        }
    }
}

fn evaluate(expr: &ConditionExpression, ctx: &RunCtx<'_>) -> Result<bool, ExecutionError> {
    let value = reference::<RouteError>(expr.left(), ctx.run_input, |key| {
        Ok(ctx.outputs.get(key).cloned())
    })
    .map_err(|_| ExecutionError::InvalidReference)?;
    let present = value.as_ref().ok_or(ExecutionError::MissingInput);
    Ok(match expr {
        ConditionExpression::Exists { .. } => value.is_some(),
        ConditionExpression::Equal { right, .. } => present? == right,
        ConditionExpression::NotEqual { right, .. } => present? != right,
        ConditionExpression::In { right, .. } => right.contains(present?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn execute(kind: &str, config: &Value) -> Result<StartOutcome, ExecutionError> {
        let node = NodeConfig::parse("test", kind, &config.to_string()).unwrap();
        assert_eq!(NodeExecutor::kind(&node), kind);
        let nr = NodeRunRecord {
            run_id: "test".into(),
            def_id: "test".into(),
            def_version: 1,
            node_key: "test".into(),
            branch_id: "main".into(),
            attempt: 1,
            status: NodeRunStatus::Running,
            port: None,
            input_json: None,
            output_json: None,
            prompt_override: None,
            role_version: None,
            thread_id: None,
            error: None,
            started_at: Some(1),
            finished_at: None,
        };
        node.start(
            &nr,
            &RunCtx {
                input: &json!({"current":[1,2]}),
                run_input: &json!({"x":1,"nil":null,"list":[{"a":true}]}),
                outputs: &BTreeMap::from([("check".into(), json!({"answer":"1"}))]),
            },
        )
        .await
    }

    #[tokio::test]
    async fn pass_through_nodes_keep_the_attempt_input() {
        for (kind, config, port) in [
            ("start", json!({}), "ok"),
            ("notify", json!({"message":"private message"}), "ok"),
            ("end", json!({"outcome":"failed"}), ""),
        ] {
            assert_eq!(
                execute(kind, &config).await.unwrap(),
                StartOutcome::Completed {
                    port: port.into(),
                    output: json!({"current":[1,2]})
                }
            );
        }
    }

    #[tokio::test]
    async fn conditions_compare_json_without_coercion_or_right_hand_expansion() {
        for (expression, expected) in [
            (
                json!({"op":"==","left":"{{run.input.x}}","right":"1"}),
                false,
            ),
            (
                json!({"op":"!=","left":"{{nodes.check.output.answer}}","right":1}),
                true,
            ),
            (
                json!({"op":"in","left":"{{run.input.list.0}}","right":[{"a":true}]}),
                true,
            ),
            (
                json!({"op":"==","left":"{{run.input.x}}","right":"{{run.input.x}}"}),
                false,
            ),
            (json!({"op":"exists","left":"{{run.input.nil}}"}), true),
            (
                json!({"op":"exists","left":"{{nodes.check.output.missing}}"}),
                false,
            ),
            (
                json!({"op":"exists","left":"{{nodes.unknown.output.missing}}"}),
                false,
            ),
        ] {
            assert_eq!(
                execute("condition", &json!({"expression":expression}))
                    .await
                    .unwrap(),
                StartOutcome::Completed {
                    port: expected.to_string(),
                    output: json!(expected)
                }
            );
        }
    }

    #[tokio::test]
    async fn missing_values_never_satisfy_negative_comparisons() {
        let config = json!({"expression":{"op":"!=","left":"{{run.input.private}}","right":0}});
        let error = execute("condition", &config).await.unwrap_err();
        assert!(!error.to_string().contains("private"));
    }

    #[tokio::test]
    async fn unsupported_nodes_fail_without_disclosing_configuration() {
        for (kind, config) in [
            ("agent", json!({"role":"private"})),
            ("command", json!({"command":"private"})),
            ("gate", json!({"prompt":"private"})),
        ] {
            let error = execute(kind, &config).await.unwrap_err().to_string();
            assert!(error.contains(kind));
            assert!(!error.contains("private"));
        }
    }
}
