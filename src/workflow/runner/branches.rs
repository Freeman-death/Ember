//! Pure fan-out planning and branch settlement rules.

use super::{NodeKind, RouteError, Value, WorkflowGraph};
use crate::workflow::def::JoinPolicy;
use std::collections::{BTreeMap, BTreeSet};

/// A split owns the first join reachable through its branches. Failure
/// routes can terminate early. Never search past a join into a later group.
pub(crate) fn split_join<'a>(
    graph: &'a WorkflowGraph,
    source: &str,
) -> Result<&'a str, RouteError> {
    let kinds: BTreeMap<_, _> = graph
        .nodes
        .iter()
        .map(|node| (node.node_key.as_str(), node.config.kind()))
        .collect();
    let Some((&root, NodeKind::Split)) = kinds.get_key_value(source) else {
        return Err(RouteError::InvalidGraph);
    };
    let mut outgoing = BTreeMap::<_, Vec<_>>::new();
    for edge in &graph.edges {
        let targets = outgoing.entry(edge.from_node.as_str()).or_default();
        targets.push(edge.to_node.as_str());
        targets.extend(edge.on_exhausted.as_deref());
    }

    let mut stack = vec![root];
    let mut visited = BTreeSet::new();
    let mut join = None;
    while let Some(key) = stack.pop() {
        if !visited.insert(key) {
            continue;
        }
        match kinds.get(key).ok_or(RouteError::InvalidGraph)? {
            NodeKind::Join => {
                if join.replace(key).is_some() {
                    return Err(RouteError::InvalidGraph);
                }
            }
            NodeKind::End => {}
            _ => stack.extend(outgoing.get(key).ok_or(RouteError::InvalidGraph)?),
        }
    }
    join.ok_or(RouteError::InvalidGraph)
}

pub(crate) fn producer(reference: &str) -> Result<Option<&str>, RouteError> {
    Ok(parse_reference(reference)?.0)
}

fn parse_reference(
    reference: &str,
) -> Result<(Option<&str>, std::str::Split<'_, char>), RouteError> {
    let path = reference
        .trim()
        .strip_prefix("{{")
        .and_then(|text| text.strip_suffix("}}"))
        .ok_or(RouteError::InvalidGraph)?;
    let mut parts = path.trim().split('.');
    let key = match (parts.next(), parts.next()) {
        (Some("run"), Some("input")) => None,
        (Some("nodes"), Some(key)) if segment(key) && parts.next() == Some("output") => Some(key),
        _ => return Err(RouteError::InvalidGraph),
    };
    let mut check = parts.clone();
    if !check.next().is_some_and(segment) || !check.all(segment) {
        return Err(RouteError::InvalidGraph);
    }
    Ok((key, parts))
}

/// Evaluate a single validated T02 reference. The caller selects the
/// producer attempt in the enclosing traversal, never a sibling's output.
pub(crate) fn reference<E: From<RouteError>>(
    reference: &str,
    run_input: &Value,
    lookup: impl FnOnce(&str) -> Result<Option<Value>, E>,
) -> Result<Option<Value>, E> {
    let (key, parts) = parse_reference(reference)?;
    let producer;
    let mut value = match key {
        Some(name) => {
            producer = lookup(name)?;
            producer.as_ref()
        }
        None => Some(run_input),
    };
    for key in parts {
        value = match value {
            Some(Value::Array(array)) => {
                key.parse::<usize>().ok().and_then(|index| array.get(index))
            }
            Some(object) => object.get(key),
            None => break,
        };
    }
    Ok(value.cloned())
}

pub(crate) fn items<E: From<RouteError>>(
    path: &str,
    run_input: &Value,
    lookup: impl FnOnce(&str) -> Result<Option<Value>, E>,
) -> Result<Vec<Value>, E> {
    match reference(path, run_input, lookup)? {
        Some(Value::Array(values)) => Ok(values),
        _ => Err(RouteError::MissingItems.into()),
    }
}

fn segment(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}

/// Any and n count settlements in arrival order, including failed tokens.
pub(crate) fn decision(
    policy: &JoinPolicy,
    total: usize,
    settled: usize,
    failed: usize,
) -> Option<&'static str> {
    let required = match policy {
        JoinPolicy::All {} => total,
        JoinPolicy::Any {} => 1,
        JoinPolicy::N { count } => count.get() as usize,
    };
    if required > total {
        return Some("fail");
    }
    (settled >= required).then_some(if failed == 0 { "ok" } else { "fail" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::def::{NodeConfig, WorkflowEdge, WorkflowNode};
    use serde_json::json;

    fn node(key: &str, kind: &str, config: &str) -> WorkflowNode {
        WorkflowNode {
            node_key: key.into(),
            label: key.into(),
            config: NodeConfig::parse(key, kind, config).unwrap(),
            break_before: false,
            pos_x: None,
            pos_y: None,
        }
    }

    fn edge(from: &str, port: &str, to: &str) -> WorkflowEdge {
        WorkflowEdge {
            edge_id: format!("{from}-{port}-{to}"),
            from_node: from.into(),
            from_port: port.into(),
            to_node: to.into(),
            max_traversals: None,
            on_exhausted: None,
        }
    }

    #[test]
    fn first_join_handles_rework_and_rejects_ambiguous_exhaustion() {
        let join = r#"{"wait_for":{"mode":"all"}}"#;
        let mut graph = WorkflowGraph {
            nodes: vec![
                node("fork", "split", "{}"),
                node("work", "command", r#"{"command":"check"}"#),
                node("merge", "join", join),
                node("later", "join", join),
                node("error", "end", r#"{"outcome":"failed"}"#),
            ],
            edges: vec![
                edge("fork", "branch", "merge"),
                edge("fork", "branch", "work"),
                edge("work", "ok", "merge"),
                edge("merge", "default", "later"),
                WorkflowEdge {
                    max_traversals: Some(2),
                    on_exhausted: Some("error".into()),
                    ..edge("work", "fail", "work")
                },
            ],
        };
        assert_eq!(split_join(&graph, "fork").unwrap(), "merge");
        graph.edges.last_mut().unwrap().on_exhausted = Some("later".into());
        assert!(matches!(
            split_join(&graph, "fork"),
            Err(RouteError::InvalidGraph)
        ));
        graph.edges = vec![edge("fork", "branch", "error")];
        assert!(matches!(
            split_join(&graph, "fork"),
            Err(RouteError::InvalidGraph)
        ));
    }

    #[test]
    fn producer_checks_the_entire_reference_before_lookup() {
        assert_eq!(producer("{{ run.input.flag }}").unwrap(), None);
        assert_eq!(
            producer("{{nodes.draft-1.output.id}}").unwrap(),
            Some("draft-1")
        );
        assert!(matches!(
            producer("{{nodes.draft-1.output.id.}}"),
            Err(RouteError::InvalidGraph)
        ));
    }

    #[test]
    fn reference_distinguishes_null_from_absent_paths_and_producers() {
        let input = json!({"values":[null,false]});
        let read = |path: &str| reference::<RouteError>(path, &input, |_| Ok(None)).unwrap();
        assert_eq!(read("{{run.input.values.0}}"), Some(Value::Null));
        assert_eq!(read("{{run.input.values.1}}"), Some(json!(false)));
        assert_eq!(read("{{run.input.values.2}}"), None);
        assert_eq!(read("{{run.input.values.0.child}}"), None);
        assert_eq!(read("{{nodes.absent.output.values}}"), None);
        assert!(matches!(
            reference("{{nodes.absent.output..bad}}", &input, |_| Ok(None)),
            Err(RouteError::InvalidGraph)
        ));
    }

    #[test]
    fn foreach_preserves_item_types_order_and_duplicates() {
        let input = json!({"plans":[{"task-list":[{"id":1},null,3,3]}]});
        let expected = vec![json!({"id":1}), Value::Null, json!(3), json!(3)];
        assert_eq!(
            items::<RouteError>(" {{ run.input.plans.0.task-list }} ", &input, |_| Ok(None))
                .unwrap(),
            expected
        );
        let from_node = items::<RouteError>(
            "{{nodes.p_1.output.plans.0.task-list}}",
            &Value::Null,
            |key| {
                assert_eq!(key, "p_1");
                Ok(Some(input))
            },
        );
        assert_eq!(from_node.unwrap(), expected);
    }

    #[test]
    fn foreach_propagates_producer_read_errors() {
        let result = items("{{nodes.plan.output.tasks}}", &Value::Null, |key| {
            assert_eq!(key, "plan");
            Err(RouteError::InvalidOutputPort)
        });
        assert!(matches!(result, Err(RouteError::InvalidOutputPort)));
    }

    #[test]
    fn foreach_rejects_missing_or_non_list_values_and_malformed_templates() {
        let input = json!({"tasks": "not a list"});
        for reference in [
            "{{run.input.tasks}}",
            "{{run.input.missing}}",
            "{{nodes.plan.output.tasks}}",
        ] {
            assert!(matches!(
                items(reference, &input, |_| Ok(None)),
                Err(RouteError::MissingItems)
            ));
        }
        for reference in [
            "{{run.input}}",
            "{{run.input..tasks}}",
            "{{nodes.plan.output}}",
            "run.input.tasks",
            "{{nodes.plan.tasks}}",
        ] {
            assert!(matches!(
                items(reference, &input, |_| Ok(None)),
                Err(RouteError::InvalidGraph)
            ));
        }
    }

    #[test]
    fn joins_count_failed_arrivals_and_resolve_empty_groups() {
        let all = JoinPolicy::All {};
        let any = JoinPolicy::Any {};
        let two = JoinPolicy::N {
            count: 2.try_into().unwrap(),
        };
        assert_eq!(decision(&all, 5, 4, 1), None);
        assert_eq!(decision(&all, 5, 5, 1), Some("fail"));
        assert_eq!(decision(&all, 0, 0, 0), Some("ok"));
        assert_eq!(decision(&any, 0, 0, 0), Some("fail"));
        assert_eq!(decision(&any, 5, 1, 1), Some("fail"));
        assert_eq!(decision(&two, 1, 0, 0), Some("fail"));
        assert_eq!(decision(&two, 5, 1, 1), None);
        assert_eq!(decision(&two, 5, 2, 1), Some("fail"));
        assert_eq!(decision(&two, 5, 2, 0), Some("ok"));
    }
}
