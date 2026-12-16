//! 定时定义的建改与读侧投影。人工通道（`rumi channel cron`）与对话工具
//! （`rumi_cron`）共用这一套合并/校验逻辑，不开第二套。本模块只加工定义数据，
//! 不派发、不写盘（落盘由调用方交给 Hub）。

use std::path::Path;

use serde_json::{json, Value};

use super::{load, load_all, read_runs, CardStep, CronDef, Watch, SELF_HEAL_RETIRED};

pub(crate) fn require_id(id: Option<&str>) -> Result<&str, String> {
    id.map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "id 不能为空".into())
}

pub(crate) fn parse_def(value: Value) -> Result<CronDef, String> {
    let def = CronDef::from_input(value).map_err(|error| format!("定时定义无效：{error}"))?;
    validate_def(&def)?;
    Ok(def)
}

/// 建卡前置校验：空标题/空目标的任务卡历史上能建出来，跑起来就是一张没法验收的空卡。
fn validate_def(def: &CronDef) -> Result<(), String> {
    let title = def.card.title.trim();
    let goal = def.card.goal.trim();
    if title.is_empty() && goal.is_empty() {
        if def.name.trim().is_empty() {
            return Err("create 需要 name，或 card.title 与 card.goal".into());
        }
        return Ok(());
    }
    if title.is_empty() {
        return Err("card.title 不能为空（任务卡首行即标题）".into());
    }
    if goal.is_empty() {
        return Err("card.goal 不能为空（任务卡需要目标）".into());
    }
    Ok(())
}

pub(crate) fn list(log: &Path) -> Result<Value, String> {
    let rows: Vec<Value> = load_all(log)
        .into_iter()
        .map(|def| {
            json!({
                "id":def.id,
                "name":def.name,
                "enabled":def.enabled,
                "next_run":def.next_run,
                "schedule":def.schedule
            })
        })
        .collect();
    Ok(json!({"phase":"listed","crons":rows}))
}

pub(crate) fn show(log: &Path, id: &str) -> Result<Value, String> {
    let def = load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    let runs = read_runs(log, id).map_err(|error| format!("读取调度历史：{error}"))?;
    Ok(json!({"phase":"shown","cron":def,"runs":runs}))
}

/// 回执补两句：被改字段的改后现值，以及「只影响下次建卡」的语义边界。
pub(crate) fn with_update_receipt(receipt: Value, changed: Value) -> Value {
    let mut receipt = receipt;
    if let Value::Object(fields) = &mut receipt {
        fields.insert("changed".into(), changed);
        fields.insert(
            "scope".into(),
            json!("cron 定义改动只影响下一次建卡，不影响已派出或在跑的任务卡"),
        );
    }
    receipt
}

fn merge_update(target: &mut Value, patch: Value) -> Result<(), String> {
    if let Value::Object(fields) = patch {
        let object = target.as_object_mut().ok_or("更新字段类型不对")?;
        for (key, value) in fields {
            let field = object
                .get_mut(&key)
                .ok_or_else(|| format!("未知更新字段 {key}"))?;
            merge_update(field, value)?;
        }
    } else {
        *target = patch;
    }
    Ok(())
}

/// 写在顶层也照收的 card 字段：路由进 card 后再走同一套 merge，不开第二套合并逻辑。
const CARD_ALIASES: [&str; 6] = ["steps", "acceptance", "no_go", "scope_note", "goal", "text"];

/// card 内字段但本轮不做顶层别名：错误文案里点明归属，别让人以为是拼错了。
const CARD_ONLY: [&str; 3] = ["title", "kind", "decisions"];

/// 运行期字段：由 hub 自己维护，patch 里出现一律拒。
const RUNTIME_KEYS: [&str; 7] = [
    "id",
    "created_by",
    "runs",
    "last_due",
    "fail_streak",
    "paused_reason",
    "next_run",
];

/// 定义里允许 patch 的顶层字段（card 单独处理，见 `normalize_patch`）。
const SAVE_KEYS: [&str; 12] = [
    "name",
    "schedule",
    "tz",
    "machine",
    "runner",
    "on_miss",
    "on_overlap",
    "on_fail",
    "defer_when_busy",
    "enabled",
    "dry_run",
    "watch",
];

/// 把顶层别名与嵌套 card 归一到一份 patch：别名塞进 card，卡内子键照收。
fn normalize_patch(patch: Value) -> Result<Value, String> {
    let Value::Object(fields) = patch else {
        return Err("update patch 必须是对象".into());
    };
    let mut out = serde_json::Map::new();
    let mut card = serde_json::Map::new();
    for (key, value) in fields {
        if key == "self_heal" {
            return Err(SELF_HEAL_RETIRED.into());
        }
        if CARD_ALIASES.contains(&key.as_str()) {
            if card.insert(key.clone(), value).is_some() {
                return Err(format!(
                    "字段 {key} 同时写在顶层与 card 内，只写一处（card.{key} 或 {key}）"
                ));
            }
            continue;
        }
        if key == "card" {
            let Value::Object(nested) = value else {
                return Err("card 必须是对象".into());
            };
            for (inner, value) in nested {
                if card.insert(inner.clone(), value).is_some() {
                    return Err(format!(
                        "字段 {inner} 同时写在顶层与 card 内，只写一处（card.{inner} 或 {inner}）"
                    ));
                }
            }
            continue;
        }
        if SAVE_KEYS.contains(&key.as_str()) {
            out.insert(key, value);
            continue;
        }
        if CARD_ONLY.contains(&key.as_str()) {
            return Err(format!("不可更新字段 {key} → 应为 card.{key}"));
        }
        if RUNTIME_KEYS.contains(&key.as_str()) {
            return Err(format!(
                "不可更新字段 {key}（运行期字段，只能由 hub 自己维护）"
            ));
        }
        return Err(format!("不可更新字段 {key}"));
    }
    if card.is_empty() && out.is_empty() {
        return Err("update patch 不能为空对象".into());
    }
    if !card.is_empty() {
        out.insert("card".into(), Value::Object(card));
    }
    Ok(Value::Object(out))
}

/// card 子键的值校验 + 回执用的现值摘要。校验不过就不往下走，盘上不会动。
fn inspect_card_patch(card: &serde_json::Map<String, Value>) -> Result<Value, String> {
    let mut seen = serde_json::Map::new();
    if let Some(value) = card.get("steps") {
        let steps: Vec<CardStep> =
            serde_json::from_value(value.clone()).map_err(|e| format!("steps 格式不对：{e}"))?;
        validate_steps(&steps)?;
        let items: Vec<Value> = steps
            .iter()
            .map(|step| json!({"n":step.n,"title":step.title}))
            .collect();
        seen.insert("steps".into(), json!({"count":steps.len(),"items":items}));
    }
    if let Some(value) = card.get("acceptance") {
        let items: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|e| format!("acceptance 格式不对（应是字符串数组）：{e}"))?;
        let limit = crate::ledger::task::CARD_ACCEPTANCE_MAX;
        if items.len() > limit {
            return Err(format!(
                "acceptance {} 条超过上限 {limit} 条；请合并后再写",
                items.len()
            ));
        }
        for (index, item) in items.iter().enumerate() {
            if item.trim().is_empty() {
                return Err(format!("acceptance 第 {} 条为空", index + 1));
            }
        }
        seen.insert("acceptance".into(), json!(items));
    }
    if let Some(value) = card.get("no_go") {
        let items: Vec<String> = serde_json::from_value(value.clone())
            .map_err(|e| format!("no_go 格式不对（应是字符串数组）：{e}"))?;
        for (index, item) in items.iter().enumerate() {
            if item.trim().is_empty() {
                return Err(format!("no_go 第 {} 条为空", index + 1));
            }
        }
        seen.insert("no_go".into(), json!(items));
    }
    for key in ["goal", "scope_note"] {
        if let Some(value) = card.get(key) {
            let text = value.as_str().ok_or_else(|| format!("{key} 应是字符串"))?;
            if text.trim().is_empty() {
                return Err(format!("{key} 不能为空"));
            }
            seen.insert(key.into(), json!(text));
        }
    }
    // text 是可选正文：空串合法，表示清掉正文。
    if let Some(value) = card.get("text") {
        let text = value.as_str().ok_or("text 应是字符串")?;
        seen.insert("text".into(), json!(text));
    }
    Ok(json!({"card":Value::Object(seen)}))
}

/// 步骤自洽：n 从 1 起连续唯一，deps 只指向存在的 n、不许自依赖，标题/目标/核对不能全空。
fn validate_steps(steps: &[CardStep]) -> Result<(), String> {
    let mut numbers: Vec<u32> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if step.n == 0 {
            return Err(format!("steps 第 {} 条的 n 不能为 0", index + 1));
        }
        if numbers.contains(&step.n) {
            return Err(format!("steps 第 {} 条的 n={} 重复", index + 1, step.n));
        }
        if step.title.trim().is_empty()
            && step.target.trim().is_empty()
            && step.check.trim().is_empty()
        {
            return Err(format!(
                "steps 第 {} 条（n={}）的 title／target／check 不能全空",
                index + 1,
                step.n
            ));
        }
        numbers.push(step.n);
    }
    let mut sorted = numbers.clone();
    sorted.sort_unstable();
    for (index, n) in sorted.iter().enumerate() {
        let want = index as u32 + 1;
        if *n != want {
            return Err(format!(
                "steps 的 n 必须从 1 起连续：缺 n={want}（现有 {sorted:?}）"
            ));
        }
    }
    for step in steps {
        for dep in &step.deps {
            if *dep == step.n {
                return Err(format!(
                    "steps 第 {} 条（n={}）不能依赖自己",
                    step.n, step.n
                ));
            }
            if !numbers.contains(dep) {
                return Err(format!(
                    "steps 第 {} 条（n={}）的 deps 指向不存在的 n={dep}",
                    step.n, step.n
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn update_def(log: &Path, id: &str, patch: Value) -> Result<(CronDef, Value), String> {
    let old = load(log, id).ok_or_else(|| format!("找不到定时任务 {id}"))?;
    if old.retired() {
        return Err(SELF_HEAL_RETIRED.into());
    }
    let patch = normalize_patch(patch)?;
    let changed = match patch.get("card") {
        Some(Value::Object(card)) => inspect_card_patch(card)?,
        _ => json!({}),
    };
    let mut merged = serde_json::to_value(&old).map_err(|error| error.to_string())?;
    if old.watch.is_none() && patch.get("watch").is_some() {
        merged["watch"] = json!(Watch::default());
    }
    let plain_keys: Vec<String> = patch
        .as_object()
        .map(|fields| {
            fields
                .keys()
                .filter(|key| key.as_str() != "card")
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    merge_update(&mut merged, patch)?;
    let def =
        serde_json::from_value(merged).map_err(|error| format!("更新字段类型不对：{error}"))?;
    // 回执贴改后现值，便于回读核对。
    let mut changed = changed;
    let current = serde_json::to_value(&def).map_err(|error| error.to_string())?;
    if let Value::Object(fields) = &mut changed {
        for key in plain_keys {
            if let Some(value) = current.get(&key) {
                fields.insert(key, value.clone());
            }
        }
    }
    Ok((def, changed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::cron::{save, CardTemplate};

    fn temp_log(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-cron-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn probe(log: &Path) -> CronDef {
        let mut def = CronDef {
            id: "c-probe".into(),
            name: "探针".into(),
            ..Default::default()
        };
        def.card = CardTemplate {
            title: "探针卡".into(),
            goal: "验证 update".into(),
            acceptance: vec!["旧验收".into()],
            steps: vec![CardStep {
                n: 1,
                title: "第一步".into(),
                target: "跑".into(),
                check: "过".into(),
                deps: vec![],
                dry: false,
            }],
            ..Default::default()
        };
        save(log, &def).expect("写定义");
        def
    }

    fn step(n: u32, deps: Vec<u32>) -> Value {
        json!({"n":n,"title":format!("第{n}步"),"target":"做","check":"过","deps":deps})
    }

    #[test]
    fn flat_steps_alias_updates_card() {
        let log = temp_log("flat-steps");
        probe(&log);
        let (def, changed) = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(2, vec![1])]}),
        )
        .expect("扁平 steps 可改");
        assert_eq!(def.card.steps.len(), 2);
        assert_eq!(def.card.steps[1].deps, vec![1]);
        assert_eq!(changed["card"]["steps"]["count"], json!(2));
        assert_eq!(
            changed["card"]["steps"]["items"][0]["title"],
            json!("第1步")
        );
        // 发给 hub 的正文与内存一致：序列化再读回还是同样两条
        let text = serde_json::to_string(&def).expect("序列化");
        let roundtrip: CronDef = serde_json::from_str(&text).expect("回读");
        assert_eq!(roundtrip.card.steps.len(), 2);
    }

    #[test]
    fn nested_card_and_flat_alias_agree() {
        let flat_log = temp_log("agree-flat");
        probe(&flat_log);
        let (flat, _) = update_def(
            &flat_log,
            "c-probe",
            json!({"scope_note":"窄口径","steps":[step(1, vec![])]}),
        )
        .expect("扁平写法");
        let nested_log = temp_log("agree-nested");
        probe(&nested_log);
        let (nested, _) = update_def(
            &nested_log,
            "c-probe",
            json!({"card":{"scope_note":"窄口径","steps":[step(1, vec![])]}}),
        )
        .expect("嵌套写法");
        assert_eq!(flat.card, nested.card);
        assert_eq!(flat.card.scope_note, "窄口径");
        // 两种写法只给一处：叠着写会被拒
        let both = update_def(
            &flat_log,
            "c-probe",
            json!({"steps":[step(1, vec![])], "card":{"steps":[step(1, vec![])]}}),
        );
        assert!(both.unwrap_err().contains("只写一处"));
    }

    #[test]
    fn create_keeps_card_text_and_legacy_defs_default_empty() {
        let log = temp_log("card-text-create");
        let body = "执行说明：先核对盘上基线，再动手改。";
        let def = parse_def(json!({
            "id":"c-text","name":"正文透传",
            "card":{"title":"探针卡","goal":"验证 text","text":body}
        }))
        .expect("create 收 text");
        assert_eq!(def.card.text, body);
        save(&log, &def).expect("写定义");
        assert_eq!(load(&log, "c-text").unwrap().card.text, body);
        // 旧定义盘上没有 text：读盘缺省为空，其余字段照旧。
        let mut legacy = serde_json::to_value(&def).unwrap();
        legacy["card"].as_object_mut().unwrap().remove("text");
        std::fs::write(
            log.join("cron").join("c-text.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let old = load(&log, "c-text").unwrap();
        assert!(old.card.text.is_empty());
        assert_eq!(old.card.goal, "验证 text");
        let _ = std::fs::remove_dir_all(&log);
    }

    #[test]
    fn update_card_text_flat_and_nested_agree() {
        let log = temp_log("card-text-update");
        probe(&log);
        let (flat, changed) =
            update_def(&log, "c-probe", json!({"text":"新正文"})).expect("顶层 text 可改");
        assert_eq!(flat.card.text, "新正文");
        assert_eq!(changed["card"]["text"], json!("新正文"));
        save(&log, &flat).unwrap();
        let (nested, _) = update_def(&log, "c-probe", json!({"card":{"text":"新正文"}}))
            .expect("嵌套 text 可改");
        assert_eq!(flat.card, nested.card);
        // 空串合法：清掉正文。
        let (cleared, _) =
            update_def(&log, "c-probe", json!({"card":{"text":""}})).expect("空串清正文");
        assert!(cleared.card.text.is_empty());
        let error = update_def(&log, "c-probe", json!({"card":{"text":123}})).unwrap_err();
        assert!(error.contains("text 应是字符串"), "{error}");
        let _ = std::fs::remove_dir_all(&log);
    }

    #[test]
    fn non_contiguous_steps_rejected() {
        let log = temp_log("gap");
        probe(&log);
        let error = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(3, vec![])]}),
        )
        .unwrap_err();
        assert!(error.contains("必须从 1 起连续"), "{error}");
        assert!(error.contains("缺 n=2"), "{error}");
        // 拒了就不动盘
        let reloaded = load(&log, "c-probe").expect("回读");
        assert_eq!(reloaded.card.steps.len(), 1);
        assert_eq!(reloaded.card.steps[0].title, "第一步");
    }

    #[test]
    fn dangling_and_self_deps_rejected() {
        let log = temp_log("deps");
        probe(&log);
        let error = update_def(&log, "c-probe", json!({"steps":[step(1, vec![9])]})).unwrap_err();
        assert!(error.contains("deps 指向不存在的 n=9"), "{error}");
        let error = update_def(
            &log,
            "c-probe",
            json!({"steps":[step(1, vec![]), step(2, vec![2])]}),
        )
        .unwrap_err();
        assert!(error.contains("不能依赖自己"), "{error}");
        let error = update_def(&log, "c-probe", json!({"steps":[step(2, vec![])]})).unwrap_err();
        assert!(error.contains("缺 n=1"), "{error}");
    }

    #[test]
    fn acceptance_limit_and_empty_items_rejected() {
        let log = temp_log("acceptance");
        probe(&log);
        let too_many = json!({"acceptance":["a","b","c","d","e","f"]});
        let error = update_def(&log, "c-probe", too_many).unwrap_err();
        assert!(error.contains("超过上限 5 条"), "{error}");
        let blank = update_def(&log, "c-probe", json!({"acceptance":["a","  "]})).unwrap_err();
        assert!(blank.contains("第 2 条为空"), "{blank}");
        let empty_no_go = update_def(&log, "c-probe", json!({"no_go":["","x"]})).unwrap_err();
        assert!(empty_no_go.contains("no_go 第 1 条为空"), "{empty_no_go}");
        let (def, changed) =
            update_def(&log, "c-probe", json!({"acceptance":["a","b"]})).expect("两条可以");
        assert_eq!(def.card.acceptance, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(changed["card"]["acceptance"], json!(["a", "b"]));
    }

    #[test]
    fn unknown_and_layered_keys_rejected_with_hint() {
        let log = temp_log("keys");
        probe(&log);
        let layered = update_def(&log, "c-probe", json!({"title":"换标题"})).unwrap_err();
        assert!(layered.contains("不可更新字段 title"), "{layered}");
        assert!(layered.contains("应为 card.title"), "{layered}");
        let runtime = update_def(&log, "c-probe", json!({"next_run":1})).unwrap_err();
        assert!(runtime.contains("运行期字段"), "{runtime}");
        let unknown = update_def(&log, "c-probe", json!({"whatever":1})).unwrap_err();
        assert_eq!(unknown, "不可更新字段 whatever");
    }

    #[test]
    fn existing_whitelist_fields_still_work() {
        let log = temp_log("whitelist");
        probe(&log);
        let (def, changed) = update_def(&log, "c-probe", json!({"enabled":false,"machine":"mac"}))
            .expect("照旧可改");
        assert!(!def.enabled);
        assert_eq!(def.machine, "mac");
        // 只改调度字段时不编造 card 摘要，但贴出被改字段的新值
        assert!(changed.get("card").is_none());
        assert_eq!(changed["enabled"], json!(false));
        assert_eq!(changed["machine"], json!("mac"));
        assert_eq!(def.card.acceptance, vec!["旧验收".to_string()]);
    }

    #[test]
    fn update_can_enable_and_clear_watch_on_existing_cron() {
        let log = temp_log("watch");
        probe(&log);
        let (def, changed) = update_def(
            &log,
            "c-probe",
            json!({"watch":{"task_ids":["task-a"],"recheck_minutes":120}}),
        )
        .unwrap();
        assert_eq!(changed["watch"]["task_ids"], json!(["task-a"]));
        assert_eq!(def.watch.as_ref().unwrap().recheck_minutes, 120);
        save(&log, &def).unwrap();
        let (def, changed) = update_def(
            &log,
            "c-probe",
            json!({"watch":{"follow_latest_task":true}}),
        )
        .unwrap();
        assert_eq!(changed["watch"]["follow_latest_task"], json!(true));
        let watch = def.watch.as_ref().unwrap();
        assert!(watch.follow_latest_task);
        assert_eq!(watch.task_ids, ["task-a"]);
        save(&log, &def).unwrap();
        let (def, _) = update_def(&log, "c-probe", json!({"watch":null})).unwrap();
        assert!(def.watch.is_none());
    }
}