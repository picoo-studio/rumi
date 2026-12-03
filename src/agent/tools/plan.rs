use std::collections::HashSet;

use serde_json::{json, Value};

use rumi_core::protocol::{PlanMeta, Todo, TodoStatus};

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
        if args.get("acceptance_result").is_some() {
            return Err("rumi_plan 不再接受验收结论，请用 rumi_task.verify 写入".into());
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
    for (index, item) in items.iter().enumerate() {
        // 报错带上第几条与 id：否则模型不知道改哪一条，只能整表重写。
        let at = index + 1;
        if item.id.trim().is_empty()
            || item.id.len() > 80
            || !ids.insert(&item.id)
            || item.title.trim().is_empty()
            || item.title.chars().count() > 240
        {
            return Err(format!(
                "rumi_plan item {at} (id={:?}): needs a unique nonempty id of at most 80 bytes and a title of 1-240 characters",
                item.id
            ));
        }
        if item.n.is_some_and(|n| n == 0 || !ns.insert(n)) {
            return Err(format!(
                "rumi_plan item {at} (id={:?}): step n must be unique and start from 1, got {:?}",
                item.id, item.n
            ));
        }
        if item.summary.chars().count() > 400 {
            return Err(format!(
                "rumi_plan item {at} (id={:?}): summary is {} characters, at most 400 allowed",
                item.id,
                item.summary.chars().count()
            ));
        }
    }
    let running: Vec<&str> = items
        .iter()
        .filter(|i| i.status == TodoStatus::InProgress)
        .map(|i| i.id.as_str())
        .collect();
    if running.len() > 1 {
        return Err(format!(
            "rumi_plan allows at most one running step, got {}: {}",
            running.len(),
            running.join(", ")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(id: &str, title: &str, n: Option<u32>) -> Todo {
        Todo {
            id: id.into(),
            title: title.into(),
            status: TodoStatus::Pending,
            n,
            ..Todo::default()
        }
    }

    #[test]
    fn errors_name_the_offending_item() {
        let items = vec![todo("a", "第一步", None), todo("b", "", None)];
        let err = validate(&items).unwrap_err();
        assert!(err.contains("item 2"), "{err}");
        assert!(err.contains("\"b\""), "{err}");

        let items = vec![todo("a", "x", Some(1)), todo("b", "y", Some(1))];
        let err = validate(&items).unwrap_err();
        assert!(err.contains("item 2"), "{err}");
        assert!(err.contains("got Some(1)"), "{err}");

        let mut items = vec![todo("a", "x", None)];
        items[0].summary = "长".repeat(401);
        let err = validate(&items).unwrap_err();
        assert!(err.contains("item 1") && err.contains("401"), "{err}");

        let mut first = todo("a", "x", None);
        first.status = TodoStatus::InProgress;
        let mut second = todo("b", "y", None);
        second.status = TodoStatus::InProgress;
        let err = validate(&[first, second]).unwrap_err();
        assert!(err.contains("got 2: a, b"), "{err}");
    }

    #[test]
    fn valid_items_pass() {
        assert!(validate(&[todo("a", "第一步", Some(1)), todo("b", "第二步", Some(2))]).is_ok());
    }
}

impl super::Tool for Plan {
    fn name(&self) -> &'static str {
        "rumi_plan"
    }

    fn description(&self) -> &'static str {
        "维护当前工作会话的内存计划：目标、范围、步骤、进度和待检查清单。步骤只留没做的：做完的从 items 移除；每轮收尾把这一轮真正做完的写进任务卡 result 的「已做」，每条带落点（文件/提交/卡号），没做的留在「还差」。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {"type": "string", "description": "动作与目标，一句话"},
                "scope": {"type": "string", "description": "范围：改哪里、落点"},
                "no_go": {"type": "array", "items": {"type": "string"}, "description": "禁区"},
                "acceptance": {"type": "array", "items": {"type": "string"}, "description": "待验清单，不含通过或失败结论"},
                "items": {
                    "type": "array", "maxItems": 32,
                    "description": "当前会话步骤快照；最多一个 running。完成步骤只表示计划进度。",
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
