//! 侧车压缩/裁剪与链接维护策略（自 store.rs 抽离）。
//!
//! 存储层（store.rs）只管锁与原子读写；策略集中在本模块：
//! - 事件侧车裁剪：卡片超过 `CARD_LIMIT_BYTES` 时把最早的整条事件移进侧车，
//!   `events_archived` 计数、读时拼回，事件流与压缩前一致；
//! - 外链去重：归一＋去重合并，盘上旧链接是历史事实，不随新快照丢失；
//! - 笔记链接重写：笔记改名/合并后同步卡上 `kind=note` 链接，不留死链。
//!
//! 依赖方向：本模块调用 store 的锁/读/写原语（`store::snapshot_lock`、
//! `store::save_locked` 等），store 落盘前回调 `spill_events`/`merge_external_links`。

use super::store;
use super::*;

/// 单张任务卡落盘上限。超出后把最早的整条事件挪到侧车文件，卡本身降回上限内。
const CARD_LIMIT_BYTES: usize = 48 * 1024;
/// 窗口里至少留这么多条，避免一条超长事件把窗口清空、看不出最近在干什么。
const EVENTS_MIN_KEEP: usize = 3;

/// 事件侧车（卡内窗口移出的早期事件）按类型住在 `event/sidecar/`。
fn event_sidecar(data: &Path, id: &str) -> PathBuf {
    sidecar_dir(data).join(format!("{id}.json"))
}

pub(crate) fn sidecar_dir(data: &Path) -> PathBuf {
    store::dir(data).join("event").join("sidecar")
}

pub(crate) fn legacy_sidecar_path(data: &Path, id: &str) -> PathBuf {
    store::dir(data).join("event").join(format!("{id}.json"))
}

fn pretty_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec_pretty(value).map_or(0, |bytes| bytes.len())
}

/// 卡内窗口装满后，把最早的整条事件挪到侧车文件。
///
/// 只移动不删：`events_archived` 记已移出条数，`archived_events` 原样读回，
/// 展示层读的时候拼回去，看到的事件流和压缩前一致。
/// 侧车写失败就保持原样——宁可卡片大一点，也不能凭空少事件。
pub(super) fn spill_events(data: &Path, rec: &mut TaskRecord) {
    if rec.events.len() <= EVENTS_MIN_KEEP {
        return;
    }
    let total = pretty_len(rec);
    if total <= CARD_LIMIT_BYTES {
        return;
    }
    // 单条事件的落盘宽度：事件在 pretty 里每行缩进两格。
    let widths: Vec<usize> = rec
        .events
        .iter()
        .map(|event| pretty_len(event) + 16)
        .collect();
    let events_bytes: usize = widths.iter().sum();
    let body = total.saturating_sub(events_bytes);
    let budget = CARD_LIMIT_BYTES.saturating_sub(body + 512);
    let mut size = 0usize;
    let mut start = rec.events.len();
    for index in (0..rec.events.len()).rev() {
        let keeps_enough = rec.events.len() - index <= EVENTS_MIN_KEEP;
        if size + widths[index] > budget && !keeps_enough {
            break;
        }
        size += widths[index];
        start = index;
    }
    if start == 0 {
        return;
    }
    let mut spilled: Vec<TaskStep> = rec.events[..start].to_vec();
    // 移出去的就不在卡里了，别让侧车留一条永远 running 的记录。
    for event in &mut spilled {
        if event.status == StepStatus::Running {
            event.status = StepStatus::Done;
            if event.ended_ms == 0 {
                event.ended_ms = event.started_ms;
            }
        }
    }
    let count = spilled.len() as u32;
    if write_sidecar(data, &rec.id, &spilled).is_err() {
        return;
    }
    rec.events.drain(..start);
    rec.events_archived = rec.events_archived.saturating_add(count);
}

fn parse_sidecar(path: &Path) -> Vec<TaskStep> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<TaskStep>>(&bytes).ok())
        .unwrap_or_default()
}

fn read_sidecar(data: &Path, id: &str) -> Vec<TaskStep> {
    let path = event_sidecar(data, id);
    if path.exists() {
        return parse_sidecar(&path);
    }
    parse_sidecar(&legacy_sidecar_path(data, id))
}

/// 旧平铺侧车搬进 `sidecar/`：目标不存在就原子改名；两者并存（混版窗口）
/// 就把旧内容并到新文件前面再移除旧文件。返回是否发生了搬迁。
pub(crate) fn migrate_legacy_sidecar(data: &Path, id: &str) -> std::io::Result<bool> {
    let legacy = legacy_sidecar_path(data, id);
    if !legacy.exists() {
        return Ok(false);
    }
    let path = event_sidecar(data, id);
    std::fs::create_dir_all(sidecar_dir(data))?;
    if !path.exists() {
        std::fs::rename(&legacy, &path)?;
        return Ok(true);
    }
    let mut merged = parse_sidecar(&legacy);
    merged.extend(parse_sidecar(&path));
    let bytes = serde_json::to_vec(&merged).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    if let Err(error) = std::fs::remove_file(&legacy) {
        crate::log_err(data, &format!("旧事件侧车移除失败 {id}: {error}"));
    }
    Ok(true)
}

fn write_sidecar(data: &Path, id: &str, fresh: &[TaskStep]) -> std::io::Result<()> {
    std::fs::create_dir_all(sidecar_dir(data))?;
    migrate_legacy_sidecar(data, id)?;
    let path = event_sidecar(data, id);
    let mut all = read_sidecar(data, id);
    all.extend(fresh.iter().cloned());
    let bytes = serde_json::to_vec(&all).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 侧车里已移出的早期事件（按原顺序），接在卡内窗口之前。
#[cfg(test)]
pub fn archived_events(data: &Path, id: &str) -> Vec<TaskStep> {
    if !store::safe(id) {
        return Vec::new();
    }
    read_sidecar(data, id)
}

/// 外链归一＋去重：kind 小写、字段 trim；kind/ref/open 任一为空拒收；
/// 四字段全同的已有链接直接复用，不重复追加。返回落入列表的那一条。
pub(super) fn maybe_push_external_link(
    links: &mut Vec<rumi_core::protocol::TaskExternalLink>,
    mut link: rumi_core::protocol::TaskExternalLink,
) -> Option<&rumi_core::protocol::TaskExternalLink> {
    link.kind = link.kind.trim().to_lowercase();
    link.r#ref = link.r#ref.trim().to_string();
    link.open = link.open.trim().to_string();
    link.label = link.label.trim().to_string();
    if link.kind.is_empty() || link.r#ref.is_empty() || link.open.is_empty() {
        return None;
    }
    if let Some(index) = links.iter().position(|existing| {
        existing.kind == link.kind
            && existing.r#ref == link.r#ref
            && existing.open == link.open
            && existing.label == link.label
    }) {
        return Some(&links[index]);
    }
    links.push(link);
    links.last()
}

/// 保存时合并外链：盘上旧链接是历史事实，新快照没带就沿用；
/// 带来的逐条归一去重后追加，重复项不膨胀列表。
pub(super) fn merge_external_links(
    rec: &mut TaskRecord,
    previous_links: Vec<rumi_core::protocol::TaskExternalLink>,
) {
    let incoming_links = std::mem::take(&mut rec.external_links);
    rec.external_links = previous_links;
    for link in incoming_links {
        maybe_push_external_link(&mut rec.external_links, link);
    }
}

pub(crate) fn add_external_link(
    data: &Path,
    id: &str,
    link: rumi_core::protocol::TaskExternalLink,
) -> std::io::Result<rumi_core::protocol::TaskExternalLink> {
    let _lock = store::snapshot_lock(data, id)?;
    let mut rec = store::load_current(data, id)
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    let link = maybe_push_external_link(&mut rec.external_links, link)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "任务链接缺少有效字段")
        })?
        .clone();
    store::save_locked(data, rec)?;
    Ok(link)
}

fn note_stem(name: &str) -> &str {
    let trimmed = name.trim();
    trimmed.strip_suffix(".md").unwrap_or(trimmed)
}

/// 笔记改名/合并后同步任务卡上的 `kind=note` 链接，免得旧名留在卡上变成死链。
///
/// 只换指向旧名的项：`ref` 保留原来的 `.md` 写法，`label` 里出现的旧名一并替换。
/// 返回被改动的卡片数；读不到或写不进的任务跳过，不打断改名本身。
pub(crate) fn rewrite_note_links(data: &Path, old: &str, new: &str) -> usize {
    if old == new || old.trim().is_empty() || new.trim().is_empty() {
        return 0;
    }
    let mut touched = 0;
    // 先无锁扫出候选，再逐卡持锁重读改写；一次只持一把卡锁，不拿旧快照覆盖并发更新。
    for candidate in store::all_disk(data) {
        let hits = |links: &[rumi_core::protocol::TaskExternalLink]| {
            links
                .iter()
                .any(|link| link.kind == "note" && note_stem(&link.r#ref) == old)
        };
        if !hits(&candidate.external_links) {
            continue;
        }
        let Ok(_lock) = store::snapshot_lock(data, &candidate.id) else {
            continue;
        };
        let Some(mut rec) = store::load_current(data, &candidate.id) else {
            continue;
        };
        let mut changed = false;
        for link in &mut rec.external_links {
            if link.kind != "note" || note_stem(&link.r#ref) != old {
                continue;
            }
            let with_md = link.r#ref.trim_end().ends_with(".md");
            link.r#ref = if with_md {
                format!("{new}.md")
            } else {
                new.to_string()
            };
            if link.label.contains(old) {
                link.label = link.label.replace(old, new);
            }
            changed = true;
        }
        if !changed {
            continue;
        }
        rec.updated_ms = rumi_core::protocol::now_ms();
        if store::save_locked(data, rec).is_ok() {
            touched += 1;
        }
    }
    touched
}