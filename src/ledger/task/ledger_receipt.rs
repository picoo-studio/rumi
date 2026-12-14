use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use rumi_core::protocol::AcceptanceResult;
use serde::Deserialize;

use super::{TaskRecord, TaskStatus};

const PREFIX: &str = "ledger:";
const MAX_TARGETS: usize = 20;

pub(crate) fn ledger_targets(reference: &str) -> Result<Option<HashSet<String>>, String> {
    let Some(list) = reference.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    let mut ids = HashSet::new();
    for id in list.split(',').map(str::trim) {
        if !super::safe(id) || !ids.insert(id.to_owned()) || ids.len() > MAX_TARGETS {
            return Err(format!(
                "ledger: 需列出 1 至 {MAX_TARGETS} 个不重复的完整任务 ID"
            ));
        }
    }
    Ok(Some(ids))
}

pub(crate) type LedgerChecks<'a> = Vec<(&'a str, Vec<(&'a str, TaskStatus)>)>;

pub(crate) fn ledger_checks<'a>(
    ids: &HashSet<String>,
    checks: &'a [String],
) -> Result<LedgerChecks<'a>, String> {
    let mut covered = HashSet::new();
    let mut parsed = Vec::new();
    for check in checks {
        let Some(list) = check.strip_prefix(PREFIX) else {
            continue;
        };
        let mut group = Vec::new();
        for pair in list.split(',') {
            let (id, status) = pair
                .split_once('=')
                .ok_or("账本验收项格式应为 ledger:任务ID=状态")?;
            let id = id.trim();
            let status =
                TaskStatus::from_name(status.trim()).ok_or("账本验收项包含未知任务状态")?;
            if !ids.contains(id) || !covered.insert(id) {
                return Err("账本验收项只能核对已登记的任务，每张恰好一次".into());
            }
            group.push((id, status));
        }
        parsed.push((check.as_str(), group));
    }
    if covered.len() != ids.len() {
        return Err("账本验收项未覆盖所有已登记的任务".into());
    }
    Ok(parsed)
}

pub(crate) fn ledger_target(data: &Path, id: &str) -> Option<TaskRecord> {
    super::load_current(data, id)
        .filter(|card| !card.deleted && card.id == id && card.scope == "room")
}

#[derive(Deserialize)]
struct Delivery {
    task_statuses: Vec<DeliveryRow>,
}

#[derive(Deserialize)]
struct DeliveryRow {
    task_id: String,
    status: TaskStatus,
}

pub(crate) fn review_ledger_delivery(
    data: &Path,
    record: &TaskRecord,
    targets: &HashSet<String>,
    checks: LedgerChecks<'_>,
) -> Result<Vec<AcceptanceResult>, String> {
    let delivery: Delivery = serde_json::from_str(record.current_delivery_result())
        .map_err(|error| format!("账本交付回执缺少有效的 task_statuses JSON：{error}"))?;
    let mut claimed = BTreeMap::new();
    for row in delivery.task_statuses {
        if !targets.contains(&row.task_id) || claimed.insert(row.task_id, row.status).is_some() {
            return Err("账本交付回执包含未登记或重复的任务".into());
        }
    }
    let open = record.current_acceptance_checks();
    Ok(checks
        .into_iter()
        .filter(|(text, _)| {
            open.iter()
                .any(|row| row.text == *text && row.result == "unverified")
        })
        .map(|(text, group)| {
            let evidence = group
                .into_iter()
                .map(|(id, expected)| {
                    if claimed.get(id) != Some(&expected) {
                        return Err(format!(
                            "{id}：当前交付回执未报告预期状态 {}",
                            expected.as_str()
                        ));
                    }
                    let card = ledger_target(data, id)
                        .ok_or_else(|| format!("{id}：无法读取房间任务账本"))?;
                    if card.status != expected {
                        return Err(format!(
                            "{id}：账本状态为 {}，不等于回执中的 {}",
                            card.status.as_str(),
                            expected.as_str()
                        ));
                    }
                    Ok(format!(
                        "{id}={}（账本更新时间 {}）",
                        expected.as_str(),
                        card.updated_ms
                    ))
                })
                .collect::<Result<Vec<_>, _>>();
            let (result, evidence) = match evidence {
                Ok(proofs) => ("pass", format!("Hub 独立回读：{}", proofs.join("；"))),
                Err(reason) => ("unverified", reason),
            };
            AcceptanceResult {
                text: text.into(),
                result: result.into(),
                evidence,
                step: 0,
            }
        })
        .collect())
}
