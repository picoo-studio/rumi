//! 项目决策与口径账：只记录已经由人确认、会被后续任务继承的事实。
//!
//! 和任务账本分开：这里不存任务状态，也不替代笔记正文；口径卡有稳定 ID、版本、
//! 适用范围、状态和替代关系。模型工具只能提出草案；生效、替代、撤销由用户的
//! 显式操作（TUI `/口径` 确认）经 Hub 落账。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ledger::task::{self, TaskRecord};

const BOOK_FILE: &str = "decisions.json";
const MAX_SCOPE: usize = 80;
const MAX_TITLE: usize = 160;
const MAX_STATEMENT: usize = 4000;
const MAX_EVIDENCE: usize = 4000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionKind {
    #[default]
    Rule,
    Goal,
    Metric,
}

impl DecisionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Goal => "goal",
            Self::Metric => "metric",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rule" | "规则" => Ok(Self::Rule),
            "goal" | "目标" => Ok(Self::Goal),
            "metric" | "指标" | "口径" => Ok(Self::Metric),
            other => Err(format!("口径卡类型无效：{other}（可用 goal/rule/metric）")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    #[default]
    Draft,
    Active,
    Superseded,
    Retracted,
}

impl DecisionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Retracted => "retracted",
        }
    }
}

/// 钉在任务卡/cron 上的一版口径快照。后续口径替代不会改写这份快照，
/// 但引用它的任务/定时任务可以被核对出已落后。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecisionPin {
    pub id: String,
    pub revision: u32,
    pub scope: String,
    pub kind: DecisionKind,
    pub title: String,
    pub statement: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Decision {
    pub id: String,
    pub revision: u32,
    pub scope: String,
    pub kind: DecisionKind,
    pub title: String,
    pub statement: String,
    pub evidence: String,
    pub status: DecisionStatus,
    pub supersedes: String,
    pub superseded_by: String,
    pub created_by: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub confirmed_by: String,
    pub confirmed_ms: u64,
}

impl Default for Decision {
    fn default() -> Self {
        Self {
            id: String::new(),
            revision: 0,
            scope: String::new(),
            kind: DecisionKind::Rule,
            title: String::new(),
            statement: String::new(),
            evidence: String::new(),
            status: DecisionStatus::Draft,
            supersedes: String::new(),
            superseded_by: String::new(),
            created_by: String::new(),
            created_ms: 0,
            updated_ms: 0,
            confirmed_by: String::new(),
            confirmed_ms: 0,
        }
    }
}

impl Decision {
    pub fn pin(&self) -> DecisionPin {
        DecisionPin {
            id: self.id.clone(),
            revision: self.revision,
            scope: self.scope.clone(),
            kind: self.kind,
            title: self.title.clone(),
            statement: self.statement.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    decisions: Vec<Decision>,
}

fn book_path(data: &Path) -> PathBuf {
    data.join("log").join("decision").join(BOOK_FILE)
}

fn read_book(data: &Path) -> Book {
    let path = book_path(data);
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|error| {
            crate::log_err_here(&format!("口径账 {} 无效，按空账读取：{error}", path.display()));
            Book::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Book::default(),
        Err(error) => {
            crate::log_err_here(&format!("读取口径账 {} 失败：{error}", path.display()));
            Book::default()
        }
    }
}

fn write_book(data: &Path, book: &Book) -> Result<(), String> {
    let path = book_path(data);
    let dir = path.parent().expect("decision book has parent");
    std::fs::create_dir_all(dir).map_err(|error| format!("创建口径账目录失败：{error}"))?;
    let mut text = serde_json::to_string_pretty(book)
        .map_err(|error| format!("序列化口径账失败：{error}"))?;
    text.push('\n');
    let tmp = dir.join("decisions.json.tmp");
    std::fs::write(&tmp, text).map_err(|error| format!("写入口径账失败：{error}"))?;
    std::fs::rename(&tmp, &path).map_err(|error| format!("保存口径账失败：{error}"))
}

fn text_field(args: &serde_json::Value, key: &str) -> String {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn bounded(label: &str, value: &str, max: usize) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if value.chars().count() > max {
        return Err(format!("{label}过长（最多 {max} 字）"));
    }
    if value.chars().any(char::is_control) && !value.contains('\n') {
        return Err(format!("{label}含控制字符"));
    }
    Ok(())
}

fn find<'a>(book: &'a Book, id: &str) -> Option<&'a Decision> {
    book.decisions.iter().find(|decision| decision.id == id)
}

fn find_mut<'a>(book: &'a mut Book, id: &str) -> Option<&'a mut Decision> {
    book.decisions
        .iter_mut()
        .find(|decision| decision.id == id)
}

fn sorted(mut decisions: Vec<Decision>) -> Vec<Decision> {
    decisions.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    decisions
}

fn list_result(book: &Book, scope: &str, status: &str) -> serde_json::Value {
    let status = status.trim();
    let scope = scope.trim();
    let items: Vec<Decision> = sorted(
        book.decisions
            .iter()
            .filter(|decision| {
                (scope.is_empty() || decision.scope == scope)
                    && (status.is_empty()
                        || status == "all"
                        || decision.status.as_str() == status)
            })
            .cloned()
            .collect(),
    );
    serde_json::json!({
        "ok": true,
        "count": items.len(),
        "decisions": items,
        "note": "口径卡只是草案时不能当生效口径；生效需用户显式确认，替代会在确认新卡时原子完成。"
    })
}

fn propose(data: &Path, args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let scope = text_field(args, "scope");
    let title = text_field(args, "title");
    let statement = text_field(args, "statement");
    let evidence = text_field(args, "evidence");
    let kind = DecisionKind::parse(&text_field(args, "kind"))?;
    bounded("作用域", &scope, MAX_SCOPE)?;
    bounded("标题", &title, MAX_TITLE)?;
    bounded("口径内容", &statement, MAX_STATEMENT)?;
    bounded("依据", &evidence, MAX_EVIDENCE)?;
    let supersedes = text_field(args, "supersedes");
    let mut book = read_book(data);
    if !supersedes.is_empty() {
        match find(&book, &supersedes) {
            Some(old) if old.status == DecisionStatus::Active => {}
            Some(old) => {
                return Err(format!(
                    "被替代的口径卡 {} 当前不是生效状态（{}），不能替代",
                    old.id,
                    old.status.as_str()
                ))
            }
            None => return Err(format!("找不到被替代的口径卡：{supersedes}")),
        }
    }
    let now = rumi_core::protocol::now_ms();
    let decision = Decision {
        id: format!("dc-{}", rumi_core::protocol::nid()),
        revision: 1,
        scope,
        kind,
        title,
        statement,
        evidence,
        status: DecisionStatus::Draft,
        supersedes,
        superseded_by: String::new(),
        created_by: "rumi".into(),
        created_ms: now,
        updated_ms: now,
        confirmed_by: String::new(),
        confirmed_ms: 0,
    };
    book.decisions.push(decision.clone());
    write_book(data, &book)?;
    Ok(serde_json::json!({
        "ok": true,
        "decision": decision,
        "note": format!("已建立草案 {}；尚未生效，需用户显式确认（TUI 输入 /口径 确认 {}）", decision.id, decision.id)
    }))
}

fn confirm(data: &Path, args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let id = text_field(args, "id");
    let by = {
        let who = text_field(args, "confirmed_by");
        if who.is_empty() { "user".to_string() } else { who }
    };
    let mut book = read_book(data);
    let Some(current) = find(&book, &id).cloned() else {
        return Err(format!("找不到口径卡：{id}"));
    };
    if current.status != DecisionStatus::Draft {
        return Err(format!(
            "口径卡 {} 当前状态是 {}，只有草案可以确认生效",
            id,
            current.status.as_str()
        ));
    }
    let now = rumi_core::protocol::now_ms();
    let supersedes = current.supersedes.clone();
    if !supersedes.is_empty() {
        let Some(old) = find_mut(&mut book, &supersedes) else {
            return Err(format!("被替代的口径卡不存在：{supersedes}"));
        };
        if old.status != DecisionStatus::Active {
            return Err(format!(
                "被替代的口径卡 {} 当前不是生效状态（{}），不能替代",
                old.id,
                old.status.as_str()
            ));
        }
        old.status = DecisionStatus::Superseded;
        old.superseded_by = id.clone();
        old.revision = old.revision.saturating_add(1);
        old.updated_ms = now;
    }
    let Some(decision) = find_mut(&mut book, &id) else {
        return Err(format!("找不到口径卡：{id}"));
    };
    decision.status = DecisionStatus::Active;
    decision.revision = decision.revision.saturating_add(1);
    decision.updated_ms = now;
    decision.confirmed_by = by;
    decision.confirmed_ms = now;
    let active = decision.clone();
    write_book(data, &book)?;
    let affected_tasks = tasks_using(data, &supersedes);
    let affected_crons = crons_using(data, &supersedes);
    Ok(serde_json::json!({
        "ok": true,
        "decision": active,
        "superseded": if supersedes.is_empty() { serde_json::Value::Null } else { serde_json::json!(supersedes) },
        "affected_tasks": affected_tasks,
        "affected_crons": affected_crons,
        "note": if supersedes.is_empty() {
            format!("口径卡 {} 已生效（v{}）", active.id, active.revision)
        } else {
            format!("口径卡 {} 已生效（v{}），替代 {}；旧版任务/定时任务需核对更新", active.id, active.revision, supersedes)
        }
    }))
}

fn retract(data: &Path, args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let id = text_field(args, "id");
    let mut book = read_book(data);
    let Some(decision) = find_mut(&mut book, &id) else {
        return Err(format!("找不到口径卡：{id}"));
    };
    if decision.status != DecisionStatus::Active {
        return Err(format!(
            "口径卡 {} 当前状态是 {}，只有生效卡可以撤销",
            id,
            decision.status.as_str()
        ));
    }
    let now = rumi_core::protocol::now_ms();
    decision.status = DecisionStatus::Retracted;
    decision.revision = decision.revision.saturating_add(1);
    decision.updated_ms = now;
    let decision = decision.clone();
    write_book(data, &book)?;
    Ok(serde_json::json!({
        "ok": true,
        "decision": decision,
        "affected_tasks": tasks_using(data, &id),
        "affected_crons": crons_using(data, &id),
        "note": format!("口径卡 {} 已撤销（v{}）；引用它的任务/定时任务需核对", id, decision.revision)
    }))
}

/// 读取与写入口径卡的工具入口，经 Hub 的 Note RPC 到达。
pub fn execute_in(data: &Path, args: &serde_json::Value) -> Result<serde_json::Value, String> {
    let action = args
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    match action {
        "decision_list" => {
            let book = read_book(data);
            Ok(list_result(
                &book,
                &text_field(args, "scope"),
                &text_field(args, "status"),
            ))
        }
        "decision_show" => {
            let id = text_field(args, "id");
            let book = read_book(data);
            let Some(decision) = find(&book, &id) else {
                return Err(format!("找不到口径卡：{id}"));
            };
            Ok(serde_json::json!({
                "ok": true,
                "decision": decision,
                "affected_tasks": tasks_using(data, &id),
                "affected_crons": crons_using(data, &id),
            }))
        }
        "decision_propose" => propose(data, args),
        "decision_confirm" => confirm(data, args),
        "decision_retract" => retract(data, args),
        other => Err(format!("未知口径动作：{other}")),
    }
}

/// 某作用域当前生效的口径卡（global 始终适用；空作用域只取 global）。
pub fn active_for_scope(data: &Path, scope: &str) -> Vec<DecisionPin> {
    let scope = scope.trim();
    let book = read_book(data);
    sorted(
        book.decisions
            .into_iter()
            .filter(|decision| {
                decision.status == DecisionStatus::Active
                    && (decision.scope == "global"
                        || !scope.is_empty() && decision.scope == scope)
            })
            .collect(),
    )
    .into_iter()
    .map(|decision| decision.pin())
    .collect()
}

fn tasks_using(data: &Path, decision_id: &str) -> Vec<serde_json::Value> {
    if decision_id.is_empty() {
        return Vec::new();
    }
    task::list(data)
        .into_iter()
        .filter(|record| record.decisions.iter().any(|pin| pin.id == decision_id))
        .map(|record| serde_json::json!({"id": record.id, "title": record.title, "status": record.status.as_str()}))
        .collect()
}

fn crons_using(data: &Path, decision_id: &str) -> Vec<serde_json::Value> {
    if decision_id.is_empty() {
        return Vec::new();
    }
    let dir = data.join("log").join("cron");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else { continue };
        let Ok(def) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        let pins = def.pointer("/card/decision_pins").and_then(serde_json::Value::as_array);
        if pins.is_some_and(|pins| pins.iter().any(|pin| pin.get("id").and_then(|v| v.as_str()) == Some(decision_id))) {
            rows.push(serde_json::json!({
                "id": def.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                "name": def.get("name").and_then(|v| v.as_str()).unwrap_or("")
            }));
        }
    }
    rows
}

/// 建任务卡后把当前生效口径钉到卡上；空作用域只钉 global 口径。
pub fn pin_task(data: &Path, task_id: &str, scope: &str) -> Result<Vec<DecisionPin>, String> {
    let Some(mut record) = task::load(data, task_id) else {
        return Err(format!("绑定口径时找不到任务：{task_id}"));
    };
    let explicit = scope.trim();
    // 旧卡复用/续办没显式给作用域时，保留原来钉的口径，不因 project 为空退化成只有 global。
    if explicit.is_empty() && !record.decisions.is_empty() {
        return Ok(record.decisions);
    }
    let resolved = if explicit.is_empty() {
        record.project.trim().to_string()
    } else {
        explicit.to_string()
    };
    let pins = active_for_scope(data, &resolved);
    if record.decision_scope == resolved && record.decisions == pins {
        return Ok(pins);
    }
    record.decision_scope = resolved;
    record.decisions = pins.clone();
    task::save(data, &record).map_err(|error| format!("保存任务口径绑定失败：{error}"))?;
    Ok(pins)
}

#[allow(dead_code)]
fn _record_type_marker(_: &TaskRecord) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-decision-{tag}-{}-{}",
            std::process::id(),
            rumi_core::protocol::nid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn propose(data: &Path, title: &str, scope: &str, statement: &str) -> String {
        let out = execute_in(
            data,
            &json!({
                "action": "decision_propose",
                "scope": scope,
                "kind": "metric",
                "title": title,
                "statement": statement,
                "evidence": "负责人原话"
            }),
        )
        .unwrap();
        out["decision"]["id"].as_str().unwrap().to_string()
    }

    #[test]
    fn proposal_is_only_a_draft_until_user_confirms() {
        let data = temp_data("draft");
        let missing = execute_in(&data, &json!({"action":"decision_propose","scope":"餐饮","kind":"metric","title":"有标题"}));
        assert!(missing.unwrap_err().contains("口径内容不能为空"));
        let id = propose(&data, "有效用例", "餐饮", "有效用例分母按 197 条");
        let list = execute_in(&data, &json!({"action":"decision_list","status":"active"})).unwrap();
        assert_eq!(list["count"], 0);
        assert!(active_for_scope(&data, "餐饮").is_empty());
        let draft = execute_in(&data, &json!({"action":"decision_list","status":"draft"})).unwrap();
        assert_eq!(draft["decisions"][0]["id"], id);
        assert_eq!(draft["decisions"][0]["status"], "draft");
        let bad = execute_in(&data, &json!({"action":"decision_propose","scope":"餐饮","kind":"拍脑袋","title":"x","statement":"y","evidence":"z"}));
        assert!(bad.unwrap_err().contains("口径卡类型无效"));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn confirming_supersedes_old_and_pins_new_tasks_only() {
        let data = temp_data("supersede");
        let old = propose(&data, "用例分母", "餐饮自助餐", "分母按有效用例 236 条");
        let confirmed = execute_in(&data, &json!({"action":"decision_confirm","id":old,"confirmed_by":"owner"})).unwrap();
        assert_eq!(confirmed["decision"]["status"], "active");
        assert_eq!(confirmed["decision"]["revision"], 2);

        let old_task = TaskRecord {
            id: "t-old".into(),
            title: "旧任务".into(),
            status: task::TaskStatus::Doing,
            ..Default::default()
        };
        task::save(&data, &old_task).unwrap();
        let pins = pin_task(&data, "t-old", "餐饮自助餐").unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].id, old);
        let record = task::load(&data, "t-old").unwrap();
        let prompt = crate::prompts::task_history::card(&record);
        assert!(prompt.contains("已定口径"), "{prompt}");
        assert!(prompt.contains(&format!("{old}@v2")), "{prompt}");
        assert!(prompt.contains("分母按有效用例 236 条"), "{prompt}");
        let state = crate::ledger::context::task_state(&record);
        assert!(state.contains("\"decisions\""), "{state}");
        assert!(state.contains("分母按有效用例 236 条"), "{state}");

        let new = {
            let out = execute_in(
                &data,
                &json!({
                    "action":"decision_propose","scope":"餐饮自助餐","kind":"metric","title":"用例分母",
                    "statement":"分母按平台在册 197 条","evidence":"负责人确认以新分母为准","supersedes":old
                }),
            ).unwrap();
            out["decision"]["id"].as_str().unwrap().to_string()
        };
        // 新卡仍是草案：旧卡继续生效，不能出现两个生效口径。
        assert_eq!(active_for_scope(&data, "餐饮自助餐")[0].id, old);
        let done = execute_in(&data, &json!({"action":"decision_confirm","id":new,"confirmed_by":"owner"})).unwrap();
        assert_eq!(done["superseded"], old);
        let active = active_for_scope(&data, "餐饮自助餐");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, new);
        assert_eq!(active[0].revision, 2);
        assert_eq!(active[0].statement, "分母按平台在册 197 条");
        let old_view = execute_in(&data, &json!({"action":"decision_show","id":old})).unwrap();
        assert_eq!(old_view["decision"]["status"], "superseded");
        assert_eq!(old_view["decision"]["superseded_by"], new);
        assert_eq!(old_view["affected_tasks"][0]["id"], "t-old");

        // 旧任务保留旧版快照，不静默换口径；新任务钉新版。
        let old_after = task::load(&data, "t-old").unwrap();
        assert_eq!(old_after.decisions[0].id, old);
        assert_eq!(old_after.decisions[0].statement, "分母按有效用例 236 条");
        let new_task = TaskRecord { id: "t-new".into(), title: "新任务".into(), ..Default::default() };
        task::save(&data, &new_task).unwrap();
        let new_pins = pin_task(&data, "t-new", "餐饮自助餐").unwrap();
        assert_eq!(new_pins[0].id, new);
        assert_eq!(new_pins[0].revision, 2);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn note_route_reaches_decision_store_and_preserves_reused_task_pins() {
        let data = temp_data("note-route");
        let out = crate::agent::tools::note::execute_request_in(
            &data,
            crate::agent::tools::note::NoteToolRequest {
                action: "decision_propose".into(),
                args: json!({"scope":"餐饮自助餐","kind":"rule","title":"口径优先级","statement":"先校准分母再跑全量","evidence":"用户确认"}),
            },
        )
        .unwrap();
        let id = out["decision"]["id"].as_str().unwrap().to_string();
        crate::agent::tools::note::execute_request_in(
            &data,
            crate::agent::tools::note::NoteToolRequest {
                action: "decision_confirm".into(),
                args: json!({"id":id,"confirmed_by":"owner"}),
            },
        )
        .unwrap();
        let record = TaskRecord { id: "t-keep".into(), title: "复用卡".into(), ..Default::default() };
        task::save(&data, &record).unwrap();
        pin_task(&data, "t-keep", "餐饮自助餐").unwrap();
        let kept = pin_task(&data, "t-keep", "").unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, id);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn retract_and_scope_matching_are_explicit() {
        let data = temp_data("scope");
        let global = propose(&data, "Issue 定位", "global", "Issue 只作风向标，不作为本期验收");
        let dining = propose(&data, "分母", "餐饮自助餐", "分母按 197 条");
        execute_in(&data, &json!({"action":"decision_confirm","id":global})).unwrap();
        execute_in(&data, &json!({"action":"decision_confirm","id":dining})).unwrap();
        let dining_pins = active_for_scope(&data, "餐饮自助餐");
        assert_eq!(dining_pins.len(), 2);
        assert!(dining_pins.iter().any(|pin| pin.id == global));
        let other = active_for_scope(&data, "另一个项目");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].id, global);
        let none = active_for_scope(&data, "");
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].id, global);
        let retracted = execute_in(&data, &json!({"action":"decision_retract","id":dining})).unwrap();
        assert_eq!(retracted["decision"]["status"], "retracted");
        assert!(active_for_scope(&data, "餐饮自助餐").iter().all(|pin| pin.id != dining));
        assert!(execute_in(&data, &json!({"action":"decision_retract","id":dining})).is_err());
        assert!(execute_in(&data, &json!({"action":"decision_confirm","id":dining})).is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
