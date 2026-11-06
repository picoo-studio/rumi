use std::collections::HashSet;

use serde_json::{json, Value};

use crate::protocol::{PlanMeta, Todo, TodoStatus};

pub struct Plan;

/// 一次 `rumi_plan` 调用：步骤（可省）+ 任务内容（可省）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanUpdate {
    pub items: Vec<Todo>,
    pub meta: Option<PlanMeta>,
    /// 没给 items：只更新内容，不碰步骤。
    pub meta_only: bool,
}

pub(crate) fn parse(args: &Value) -> Result<PlanUpdate, String> {
    let meta: Option<PlanMeta> = {
        let mut m = PlanMeta::default();
        let mut any = false;
        for key in ["goal", "scope", "no_go", "acceptance"] {
            if let Some(v) = args.get(key) {
                any = true;
                let ok = match key {
                    "goal" => v.as_str().map(|x| m.goal = x.trim().to_string()),
                    "scope" => v.as_str().map(|x| m.scope = x.trim().to_string()),
                    _ => serde_json::from_value::<Vec<String>>(v.clone())
                        .ok()
                        .map(|list| {
                            let list = list
                                .into_iter()
                                .map(|x| x.trim().to_string())
                                .filter(|x| !x.is_empty())
                                .collect();
                            if key == "no_go" {
                                m.no_go = list
                            } else {
                                m.acceptance = list
                            }
                        }),
                };
                ok.ok_or(format!("Invalid rumi_plan: {key}"))?;
            }
        }
        if let Some(value) = args.get("acceptance_result") {
            let results: Vec<crate::protocol::AcceptanceResult> =
                serde_json::from_value(value.clone())
                    .map_err(|error| format!("Invalid rumi_plan acceptance_result: {error}"))?;
            crate::protocol::validate_acceptance_results(&results)?;
            m.acceptance_result = Some(results);
            any = true;
        }
        (any && !m.is_empty()).then_some(m)
    };
    let Some(raw) = args.get("items") else {
        return match meta {
            Some(meta) => Ok(PlanUpdate {
                items: Vec::new(),
                meta: Some(meta),
                meta_only: true,
            }),
            None => Err("rumi_plan requires items or goal/acceptance".into()),
        };
    };
    let items: Vec<Todo> = serde_json::from_value(raw.clone())
        .map_err(|error| format!("Invalid rumi_plan: {error}"))?;
    validate(&items)?;
    Ok(PlanUpdate {
        items,
        meta,
        meta_only: false,
    })
}

pub(crate) fn validate(items: &[Todo]) -> Result<(), String> {
    if items.len() > 32 {
        return Err("rumi_plan accepts at most 32 items".into());
    }
    let mut ids = HashSet::new();
    let mut ns = HashSet::new();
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
        if item.n.is_some_and(|n| n == 0 || !ns.insert(n)) {
            return Err("rumi_plan step n must be unique and start from 1".into());
        }
        if item.summary.chars().count() > 400 {
            return Err("rumi_plan summary is at most 400 characters".into());
        }
    }
    if items
        .iter()
        .filter(|i| i.status == TodoStatus::InProgress)
        .count()
        > 1
    {
        return Err("rumi_plan allows at most one running step".into());
    }
    Ok(())
}

impl super::Tool for Plan {
    fn name(&self) -> &'static str {
        "rumi_plan"
    }

    fn description(&self) -> &'static str {
        "Record the task in Rumi's task area. Simple task: set goal + acceptance, no items. Multi-stage task: send items as steps 1..N (complete list) and update statuses; at most one running. Done steps only reset with redo. Report acceptance_result as a complete verification snapshot: exact acceptance text, pass/fail/unverified, evidence, optional corresponding step number. Only evidence-backed pass checks an item; completing a step does not. Omit results to preserve them; [] clears them."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "动作与目标，一句话"},
                "scope": {"type": "string", "description": "范围：改哪里、落点"},
                "no_go": {"type": "array", "items": {"type": "string"}, "description": "禁区"},
                "acceptance": {"type": "array", "items": {"type": "string"}, "description": "可检查的验收项"},
                "acceptance_result": {
                    "type": "array",
                    "description": "完整核对结果快照；省略保留，空数组清除。每项必须有证据或未验证原因；pass必须有对应验证证据。",
                    "items": {
                        "type": "object", "additionalProperties": false,
                        "properties": {
                            "text": {"type": "string", "description": "约定验收项原文"},
                            "result": {"type": "string", "enum": ["pass", "fail", "unverified"]},
                            "evidence": {"type": "string"},
                            "step": {"type": "integer", "minimum": 1, "description": "对应任务步骤序号；任务级验证可省略"}
                        },
                        "required": ["text", "result", "evidence"]
                    }
                },
                "items": {
                    "type": "array", "maxItems": 32,
                    "items": {
                        "type": "object", "additionalProperties": false,
                        "properties": {
                            "id": {"type": "string"},
                            "n": {"type": "integer", "minimum": 1},
                            "title": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "running", "done", "failed", "skipped", "in_progress", "completed"]},
                            "agent": {"type": "string"},
                            "summary": {"type": "string", "description": "这一步的结果，一两句"},
                            "redo": {"type": "boolean", "description": "确实要重做已完成的这一步"}
                        },
                        "required": ["id", "title", "status"]
                    }
                }
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let update = parse(args)?;
        Ok(json!({"items": update.items, "meta": update.meta, "meta_only": update.meta_only}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::Tool;

    #[test]
    fn verification_snapshots_require_unique_checks_and_evidence_for_each_result() {
        let result = json!({"text":"check","result":"pass","evidence":"cargo test","step":2});
        let update = parse(&json!({"acceptance_result":[result.clone()]})).unwrap();
        assert!(update.meta_only);
        assert_eq!(update.meta.unwrap().acceptance_result.unwrap()[0].step, 2);
        assert_eq!(
            parse(&json!({"acceptance_result":[]}))
                .unwrap()
                .meta
                .unwrap()
                .acceptance_result,
            Some(vec![])
        );
        for invalid in [
            json!([result.clone(), result.clone()]),
            json!([{"text":"check","result":"pass","evidence":" "}]),
            json!([{"text":"check","result":"fail","evidence":""}]),
            json!([{"text":"check","result":"unverified","evidence":""}]),
            json!([{"text":"","result":"pass","evidence":"check"}]),
            json!([{"text":"check","result":"done","evidence":"check"}]),
            json!(null),
        ] {
            assert!(parse(&json!({"acceptance_result":invalid})).is_err());
        }
        assert!(parse(
            &json!({"acceptance_result":[{"text":"check","result":"unverified","evidence":"fixture尚未运行"}]})
        )
        .is_ok());
    }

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

    #[test]
    fn old_format_still_parses_and_new_fields_are_optional() {
        let old = parse(&json!({"items":[{"id":"a","title":"A","status":"in_progress"}]})).unwrap();
        assert_eq!(old.items[0].status, TodoStatus::InProgress);
        assert!(old.meta.is_none() && !old.meta_only);
        let new = parse(&json!({
            "goal":"G","acceptance":["测试通过"],
            "items":[{"id":"a","n":1,"title":"A","status":"done","agent":"w","summary":"ok"},
                     {"id":"b","n":2,"title":"B","status":"running"}]
        }))
        .unwrap();
        assert_eq!(new.items[0].status, TodoStatus::Completed);
        assert_eq!(new.meta.unwrap().acceptance, vec!["测试通过".to_string()]);
        let simple = parse(&json!({"goal":"G","acceptance":["X"]})).unwrap();
        assert!(simple.meta_only && simple.items.is_empty());
        assert!(parse(&json!({})).is_err());
        assert!(parse(&json!({"items":[
            {"id":"a","title":"A","status":"running"},{"id":"b","title":"B","status":"running"}]}))
        .is_err());
    }
}
