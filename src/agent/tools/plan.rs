use std::collections::HashSet;

use serde_json::{json, Value};

use crate::protocol::Todo;

pub struct Plan;

pub(crate) fn parse(args: &Value) -> Result<Vec<Todo>, String> {
    let items: Vec<Todo> = serde_json::from_value(
        args.get("items")
            .cloned()
            .ok_or("rumi_plan requires items")?,
    )
    .map_err(|error| format!("Invalid rumi_plan: {error}"))?;
    validate(&items)?;
    Ok(items)
}

pub(crate) fn validate(items: &[Todo]) -> Result<(), String> {
    if items.len() > 32 {
        return Err("rumi_plan accepts at most 32 items".into());
    }
    let mut ids = HashSet::new();
    for item in items {
        if item.id.trim().is_empty()
            || item.id.len() > 80
            || !ids.insert(&item.id)
            || item.title.trim().is_empty()
            || item.title.chars().count() > 240
        {
            return Err(
                "rumi_plan needs unique nonempty ids and titles of 1-240 characters".into(),
            );
        }
    }
    Ok(())
}

impl super::Tool for Plan {
    fn name(&self) -> &'static str {
        "rumi_plan"
    }

    fn description(&self) -> &'static str {
        "Publish or update the current execution's todo checklist in Rumi's task area. Send the complete list, not a diff. This is a plan, not overall task acceptance."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"items": {
                "type": "array", "maxItems": 32,
                "items": {
                    "type": "object", "additionalProperties": false,
                    "properties": {
                        "id": {"type": "string"},
                        "title": {"type": "string"},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                    },
                    "required": ["id", "title", "status"]
                }
            }},
            "required": ["items"]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        Ok(json!({"items": parse(args)?}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::Tool;

    #[test]
    fn task_area_plan_validates_structured_updates_and_can_clear() {
        let item = json!({"id":"verify","title":"Run targeted tests","status":"in_progress"});
        assert!(Plan.call(&json!({"items":[item.clone()]})).is_ok());
        assert!(Plan.call(&json!({"items":[]})).is_ok());
        assert!(Plan.call(&json!({"items":[item.clone(),item]})).is_err());
        assert!(Plan
            .call(&json!({"items":[{"id":"x","title":"","status":"pending"}]}))
            .is_err());
        assert!(Plan
            .call(&json!({"items":[{"id":"x","title":"Check","status":"accepted"}]}))
            .is_err());
    }
}
