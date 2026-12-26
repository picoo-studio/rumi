//! 来源会话终态回传的持久待送达记录。
//!
//! 终态回传过去只走连接级内存队列（`outbox.rs`）与瞬时扇出：来源会话那一端断线时，
//! 这条终态就没送到；也没有重试队列，Hub 重启更是什么都不剩。现在每条回来源会话的
//! 终态（`Phase::Done` / `Phase::Error`）都按「来源会话／卡」幂等落进
//! `log/origin-delivery.json`：
//!
//! - **幂等键** `report_key`：`<来源会话>::<卡号（无卡用 job id）>::<终态 phase>::<正文摘要>`。
//!   同一个键已经在待送达表或最近已送达表里，就不再落第二份，也不会再送第二遍。
//! - **送达判定**：终态产生时来源会话有活连接（`Inner::live(asker)`），扇出已把它排进
//!   该连接的 Outbox（终态帧不丢），当场销账并把键记进最近已送达表；没有活连接就留在
//!   待送达表里（记录先落盘）。
//! - **继续送**：该人重新入会时（`Inner::greet`，在 `deliver_ok` 发完房间历史之后）
//!   按 ts 从旧到新补送待送达记录，送进连接 Outbox 才销账；送失败留在表里并记
//!   `attempts` / `last_error`。记录在磁盘上，Hub 重启后照旧补送。
//! - **有界**：待送达最多留 `PENDING_KEEP` 条（超出丢最旧），最近已送达键最多留
//!   `DELIVERED_KEEP` 个。

use super::*;
use serde::{Deserialize, Serialize};

/// 待送达记录文件（相对数据目录）。
const STORE: &str = "log/origin-delivery.json";
const PENDING_KEEP: usize = 200;
const DELIVERED_KEEP: usize = 512;

/// 一条回来源会话的终态。字段够在重连时原样重建一帧 `ServerMsg::Prog`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct OriginReport {
    pub(super) key: String,
    pub(super) session: String,
    pub(super) asker: String,
    pub(super) job_id: String,
    pub(super) card_id: String,
    pub(super) scope: Scope,
    pub(super) runner: String,
    pub(super) phase: Phase,
    pub(super) text: String,
    pub(super) ts: u64,
    pub(super) tag: String,
    pub(super) task_id: String,
    pub(super) attempts: u32,
    pub(super) last_error: String,
}

impl OriginReport {
    /// 重连补送用的那一帧。`details` 不存，补送帧不带本轮工具统计。
    pub(super) fn to_msg(&self) -> ServerMsg {
        ServerMsg::Prog {
            job_id: self.job_id.clone(),
            scope: self.scope,
            asker: self.asker.clone(),
            runner: self.runner.clone(),
            phase: self.phase,
            text: self.text.clone(),
            ts: self.ts,
            details: None,
            tag: self.tag.clone(),
            task_id: self.task_id.clone(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    pending: Vec<OriginReport>,
    #[serde(default)]
    delivered: Vec<String>,
}

/// 幂等键：来源会话 + 卡号（没有卡用 job id）+ 终态 phase + 正文摘要。
pub(super) fn report_key(
    session: &str,
    card_id: &str,
    job_id: &str,
    phase: Phase,
    text: &str,
) -> String {
    let anchor = if card_id.trim().is_empty() {
        job_id.trim()
    } else {
        card_id.trim()
    };
    format!(
        "{session}::{anchor}::{}::{digest:016x}",
        crate::ledger::phase_name(phase),
        digest = text_digest(text)
    )
}

/// FNV-1a 64 位摘要：跨进程稳定（不用随机种子的 DefaultHasher）。
fn text_digest(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn load(data: &Path) -> Store {
    let path = data.join(STORE);
    match std::fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        Err(_) => Store::default(),
    }
}

fn save(data: &Path, store: &Store) -> Result<(), String> {
    let path = data.join(STORE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let bytes = serde_json::to_vec(store).map_err(|error| error.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|error| error.to_string())
}

/// 把一条终态记进待送达表。同幂等键已在待送达表或最近已送达表里就不落第二份，返回 false。
pub(super) fn record_pending(data: &Path, report: OriginReport) -> bool {
    let mut store = load(data);
    if store.delivered.iter().any(|seen| seen == &report.key)
        || store.pending.iter().any(|seen| seen.key == report.key)
    {
        return false;
    }
    store.pending.push(report);
    if store.pending.len() > PENDING_KEEP {
        let overflow = store.pending.len() - PENDING_KEEP;
        store.pending.drain(0..overflow);
    }
    if let Err(error) = save(data, &store) {
        crate::log_err(data, &format!("来源回传待送达记录保存失败：{error}"));
        return false;
    }
    true
}

/// 这个人还没送达的终态，按 ts 从旧到新。
pub(super) fn pending_for(data: &Path, person: &str) -> Vec<OriginReport> {
    let mut pending: Vec<OriginReport> = load(data)
        .pending
        .into_iter()
        .filter(|report| report.asker == person)
        .collect();
    pending.sort_by_key(|report| report.ts);
    pending
}

/// 待送达表里还有几条（测试与诊断用）。
#[cfg(test)]
pub(super) fn pending_count(data: &Path) -> usize {
    load(data).pending.len()
}

/// 按补送结果销账：送进连接的键移出待送达表并记进最近已送达表（有界）；
/// 送失败的留在表里，累计尝试次数与最近错误。
pub(super) fn settle(data: &Path, delivered: &[String], failed: &[(String, String)]) {
    if delivered.is_empty() && failed.is_empty() {
        return;
    }
    let mut store = load(data);
    store
        .pending
        .retain(|report| !delivered.iter().any(|key| key == &report.key));
    for report in store.pending.iter_mut() {
        if let Some((_, error)) = failed.iter().find(|(key, _)| key == &report.key) {
            report.attempts = report.attempts.saturating_add(1);
            report.last_error = error.clone();
        }
    }
    for key in delivered {
        if !store.delivered.iter().any(|seen| seen == key) {
            store.delivered.push(key.clone());
        }
    }
    if store.delivered.len() > DELIVERED_KEEP {
        let overflow = store.delivered.len() - DELIVERED_KEEP;
        store.delivered.drain(0..overflow);
    }
    if let Err(error) = save(data, &store) {
        crate::log_err(data, &format!("来源回传待送达记录保存失败：{error}"));
    }
}

impl Inner {
    /// 终态回来源会话：按幂等键先记一笔，来源在线就随扇出送达并销账；
    /// 不在线就留在持久待送达表里，等该人重连（`greet`）补送。
    pub(super) fn record_origin_terminal(&mut self, msg: &ServerMsg) {
        let ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            phase,
            text,
            ts,
            tag,
            task_id,
            ..
        } = msg
        else {
            return;
        };
        if tag == rumi_core::protocol::TAG_ROUTINE {
            // 例行无变化只留在任务卡与作业日志里，断线补送也不该重放成新进展。
            return;
        }
        let asker = asker.trim();
        if asker.is_empty() || !matches!(phase, Phase::Done | Phase::Error) {
            return;
        }
        // Scope 现在只有房间对话（旧私信已下线），来源会话键就是 room。
        let session = "room";
        let card_id = if task_id.trim().is_empty() {
            crate::ledger::task::owner(&self.data, job_id).unwrap_or_default()
        } else {
            task_id.clone()
        };
        let key = report_key(session, &card_id, job_id, *phase, text);
        if self.live(asker) {
            // 扇出已把它排进来源连接（终态帧不丢）：当场销账，只留幂等键。
            settle(&self.data, std::slice::from_ref(&key), &[]);
            return;
        }
        let report = OriginReport {
            key,
            session: session.into(),
            asker: asker.into(),
            job_id: job_id.clone(),
            card_id,
            scope: *scope,
            runner: runner.clone(),
            phase: *phase,
            text: text.clone(),
            ts: *ts,
            tag: tag.clone(),
            task_id: task_id.clone(),
            attempts: 0,
            last_error: String::new(),
        };
        record_pending(&self.data, report);
    }

    /// 来源会话重连后补送持久待送达的终态：发在 Ok（房间历史）之后，按 ts 从旧到新。
    /// 送进连接 Outbox 才销账；送失败留在表里。执行端连接不收用户终态回传。
    pub(super) fn flush_origin_reports(&mut self, tx: &Outbox, key: &str, person: &str) {
        if self.seats.get(key).is_some_and(|seat| seat.agent) {
            return;
        }
        let pending = pending_for(&self.data, person);
        if pending.is_empty() {
            return;
        }
        let mut delivered = Vec::new();
        let mut failed = Vec::new();
        for report in pending {
            match deliver(tx, &report.to_msg()) {
                None => delivered.push(report.key.clone()),
                Some(error) => failed.push((report.key.clone(), error)),
            }
        }
        settle(&self.data, &delivered, &failed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-origin-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn report(key: &str, asker: &str, ts: u64) -> OriginReport {
        OriginReport {
            key: key.into(),
            session: "room".into(),
            asker: asker.into(),
            job_id: "job-1".into(),
            card_id: "1a2af8b369f-1c45".into(),
            scope: Scope::Room,
            runner: RUMI.into(),
            phase: Phase::Done,
            text: "做完了".into(),
            ts,
            tag: rumi_core::protocol::TAG_RESULT.into(),
            task_id: "1a2af8b369f-1c45".into(),
            attempts: 0,
            last_error: String::new(),
        }
    }

    #[test]
    fn report_key_is_stable_and_scoped_by_session_card_phase_text() {
        let base = report_key("room", "card-1", "job-1", Phase::Done, "做完了");
        assert_eq!(
            base,
            report_key("room", "card-1", "job-2", Phase::Done, "做完了")
        );
        assert_ne!(
            base,
            report_key("room", "card-2", "job-1", Phase::Done, "做完了")
        );
        assert_ne!(
            base,
            report_key("room", "card-1", "job-1", Phase::Error, "做完了")
        );
        assert_ne!(
            base,
            report_key("room", "card-1", "job-1", Phase::Done, "还没查到")
        );
        let no_card = report_key("room", "", "job-9", Phase::Done, "做完了");
        assert!(no_card.contains("room::job-9::done::"));
    }

    #[test]
    fn pending_record_dedupes_same_key_and_survives_reload() {
        let dir = scratch("dedupe");
        let first = report("room::card::done::1", "smc", 10);
        assert!(record_pending(&dir, first.clone()));
        assert!(!record_pending(&dir, first));
        assert_eq!(pending_count(&dir), 1);
        // 重新从磁盘读：记录还在，顺序按 ts。
        assert!(record_pending(&dir, report("room::card::done::2", "smc", 20)));
        let pending = pending_for(&dir, "smc");
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].ts, 10);
        assert!(pending_for(&dir, "other").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_removes_delivered_and_dedupes_later_inserts() {
        let dir = scratch("settle");
        let a = report("room::card::done::a", "smc", 10);
        let b = report("room::card::done::b", "smc", 20);
        record_pending(&dir, a.clone());
        record_pending(&dir, b.clone());
        settle(
            &dir,
            &[a.key.clone()],
            &[(b.key.clone(), "连接已关闭".into())],
        );
        let pending = pending_for(&dir, "smc");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].key, b.key);
        assert_eq!(pending[0].attempts, 1);
        assert_eq!(pending[0].last_error, "连接已关闭");
        // 已销账的同一条终态再触发：不再落第二份，也不会再送一遍。
        assert!(!record_pending(&dir, a));
        assert_eq!(pending_count(&dir), 1);
        settle(&dir, &[b.key.clone()], &[]);
        assert_eq!(pending_count(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
