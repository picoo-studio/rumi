//! Workflow-only pure tool; never registered in legacy Copilot builtins.
use crate::workflow::WorkflowError;
use serde_json::{json, Value};

pub(crate) const PURE_TOOL: &str = "rumi_workflow_echo";

struct Echo;

impl super::Tool for Echo {
    fn name(&self) -> &'static str {
        PURE_TOOL
    }
    fn description(&self) -> &'static str {
        "Pure local workflow echo; no I/O"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"text":{"type":"string","maxLength":8192}},
            "required":["text"],"additionalProperties":false})
    }
    fn call(&self, args: &Value) -> Result<Value, String> {
        call_pure(PURE_TOOL, args).map_err(|error| format!("{error:?}"))
    }
}

pub(crate) fn registry() -> super::Registry {
    let mut registry = super::Registry::new();
    registry.register(Echo);
    registry
}

pub(crate) fn call_pure(name: &str, args: &Value) -> Result<Value, WorkflowError> {
    if name != PURE_TOOL {
        return Err(WorkflowError::Blocked(
            "workflow side-effect tool backend is unavailable".into(),
        ));
    }
    let object = args
        .as_object()
        .ok_or_else(|| WorkflowError::InvalidState("echo needs an object".into()))?;
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| text.len() <= 8192)
        .ok_or_else(|| WorkflowError::InvalidState("echo requires text <= 8192 bytes".into()))?;
    if object.len() != 1 {
        return Err(WorkflowError::InvalidState(
            "echo rejects unknown arguments".into(),
        ));
    }
    Ok(json!({"text":text}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_tool_does_not_expand_legacy_defaults_and_rejects_bad_calls() {
        assert!(super::super::builtin().get(PURE_TOOL).is_none());
        assert!(call_pure("shell", &json!({})).is_err());
        for args in [
            json!({}),
            json!({"text":1}),
            json!({"text":"x","path":"/"}),
            json!({"text":"x".repeat(8193)}),
        ] {
            assert!(call_pure(PURE_TOOL, &args).is_err());
        }
        assert_eq!(
            call_pure(PURE_TOOL, &json!({"text":"x"})).unwrap(),
            json!({"text":"x"})
        );
    }
}
