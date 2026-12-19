use super::super::def::{ConditionExpression, NodeConfig, WorkflowNode};
use super::ValidationError;

pub(super) fn validate(
    node: &WorkflowNode,
    mut upstream: impl FnMut(&str) -> bool,
) -> Result<(), ValidationError> {
    if let Some(snapshot) = node.config.snapshot() {
        let mut check = ReferenceCheck {
            node,
            field: "snapshot.source",
            upstream: |key: &str| {
                (!matches!(node.config, NodeConfig::Gate(_)) && key == node.node_key)
                    || upstream(key)
            },
        };
        let source = snapshot.source.trim();
        if source.contains("{{") || source.contains("}}") {
            let reference = source
                .strip_prefix("{{")
                .and_then(|s| s.strip_suffix("}}"))
                .ok_or_else(|| check.malformed())?;
            check.reference(reference)?;
        }
    }
    let (field, text, single_reference) = match &node.config {
        NodeConfig::Agent(config) => {
            let Some(brief) = &config.brief_template else {
                return Ok(());
            };
            ("brief_template", brief, false)
        }
        NodeConfig::Command(config) => ("command", &config.command, false),
        NodeConfig::Gate(config) => ("prompt", &config.prompt, false),
        NodeConfig::Condition(config) => {
            let left = match &config.expression {
                ConditionExpression::Equal { left, .. }
                | ConditionExpression::NotEqual { left, .. }
                | ConditionExpression::In { left, .. }
                | ConditionExpression::Exists { left } => left,
            };
            ("expression.left", left, true)
        }
        NodeConfig::Foreach(config) => ("items", &config.items, true),
        NodeConfig::Notify(config) => ("message", &config.message, false),
        _ => return Ok(()),
    };
    let mut check = ReferenceCheck {
        node,
        field,
        upstream,
    };
    if single_reference {
        let reference = text
            .trim()
            .strip_prefix("{{")
            .and_then(|text| text.strip_suffix("}}"))
            .ok_or_else(|| check.malformed())?;
        return check.reference(reference);
    }
    let mut rest = text.as_str();
    while let Some((_, template)) = rest.split_once("{{") {
        let (reference, tail) = template.split_once("}}").ok_or_else(|| check.malformed())?;
        check.reference(reference)?;
        rest = tail;
    }
    Ok(())
}

struct ReferenceCheck<'a, F> {
    node: &'a WorkflowNode,
    field: &'static str,
    upstream: F,
}

impl<F: FnMut(&str) -> bool> ReferenceCheck<'_, F> {
    fn malformed(&self) -> ValidationError {
        ValidationError::MalformedTemplate {
            node_key: self.node.node_key.clone(),
            field: self.field,
        }
    }

    fn reference(&mut self, reference: &str) -> Result<(), ValidationError> {
        let mut parts = reference.trim().split('.');
        let root = parts.next();
        let next = parts.next();
        if self.field != "snapshot.source"
            && root == Some("item")
            && matches!(self.node.config, NodeConfig::Agent(_))
        {
            return if next.is_none_or(segment) && parts.all(segment) {
                Ok(())
            } else {
                Err(self.malformed())
            };
        }
        let producer = match (root, next) {
            (Some("run"), Some("input")) => None,
            (Some("nodes"), Some(key)) if segment(key) && parts.next() == Some("output") => {
                Some(key)
            }
            _ => return Err(self.malformed()),
        };

        if !parts.next().is_some_and(segment) || !parts.all(segment) {
            return Err(self.malformed());
        }
        if let Some(ref_node) = producer {
            if !(self.upstream)(ref_node) {
                return Err(ValidationError::TemplateUpstream {
                    node_key: self.node.node_key.clone(),
                    field: self.field,
                    ref_node: ref_node.to_owned(),
                });
            }
        }
        Ok(())
    }
}

fn segment(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}
