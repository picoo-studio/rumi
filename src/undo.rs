//! 文件改动回滚：每轮第一次碰到某个文件前先把它原来的内容存成一份快照；
//! 一轮结束把这一批落成 manifest，`/undo` 取最近一批原样放回（新建的删掉、删掉的恢复）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub(crate) struct Undo { inner: Arc<Mutex<State>> }

struct State { enabled: bool, root: PathBuf, pending: Option<Batch>, seq: u64 }

struct Batch { dir: Option<PathBuf>, entries: Vec<Entry>, next: u32 }

#[derive(Serialize, Deserialize)]
struct Entry { path: PathBuf, #[serde(default)] blob: Option<String> }

#[derive(Serialize, Deserialize)]
struct Manifest { entries: Vec<Entry> }

impl Undo {
    /// `base` 是存放批次目录的根（如 `~/.rumi-backups/undo`）；`enabled=false` 时一切快照都是空操作。
    pub(crate) fn new(enabled: bool, base: PathBuf) -> Self {
        Self { inner: Arc::new(Mutex::new(State { enabled, root: base, pending: None, seq: 0 })) }
    }

    pub(crate) fn disabled() -> Self { Self::new(false, PathBuf::new()) }

    /// 新一轮开始：开一批新的改动记录（上一轮没提交的丢弃）。
    pub(crate) fn begin_turn(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !st.enabled { return; }
        st.pending = Some(Batch { dir: None, entries: Vec::new(), next: 0 });
    }

    /// 写入/修改/删除前调用：把当前文件原样存一份；同一轮同一路径只存第一次（保留轮初状态）。
    pub(crate) fn snapshot(&self, path: &Path) -> Result<(), String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let State { enabled, root, pending, .. } = &mut *st;
        if !*enabled { return Ok(()); }
        let Some(batch) = pending.as_mut() else { return Ok(()); };
        if batch.entries.iter().any(|e| e.path == path) { return Ok(()); }
        let blob = match fs::metadata(path) {
            Ok(m) if m.is_file() => Some(fs::read(path).map_err(|e| format!("读 {} 失败：{e}", path.display()))?),
            Ok(_) => return Err(format!("{} 不是普通文件，无法记录撤销快照", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("查看 {} 失败：{e}", path.display())),
        };
        if batch.dir.is_none() {
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let dir = root.join(format!(".staging-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).map_err(|e| format!("建撤销快照目录失败：{e}"))?;
            batch.dir = Some(dir);
        }
        let dir = batch.dir.clone().unwrap_or_default();
        let name = if let Some(bytes) = blob {
            let n = format!("data-{}", batch.next);
            batch.next += 1;
            fs::write(dir.join(&n), bytes).map_err(|e| format!("写撤销快照失败：{e}"))?;
            Some(n)
        } else { None };
        batch.entries.push(Entry { path: path.to_path_buf(), blob: name });
        Ok(())
    }

    /// 一轮收尾：把这一批落成 manifest（空批不留目录）。
    pub(crate) fn commit_turn(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !st.enabled { return; }
        let Some(batch) = st.pending.take() else { return; };
        let Some(dir) = batch.dir else { return; };
        if batch.entries.is_empty() { let _ = fs::remove_dir_all(&dir); return; }
        let manifest = serde_json::to_vec_pretty(&Manifest { entries: batch.entries }).unwrap_or_default();
        if fs::write(dir.join("manifest.json"), manifest).is_err() { let _ = fs::remove_dir_all(&dir); return; }
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        loop {
            st.seq += 1;
            let target = st.root.join(format!("{:016}-{}", millis, st.seq));
            if target.exists() { continue; }
            if fs::rename(&dir, &target).is_err() { let _ = fs::remove_dir_all(&dir); }
            break;
        }
    }

    /// 撤销最近一批：放回原内容或删掉本轮新建的文件；成功后删掉这批记录。返回给人看的回执行。
    pub(crate) fn undo_last(&self) -> Result<Vec<String>, String> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !st.enabled { return Err("没有可撤销的改动".to_string()); }
        let mut dirs: Vec<PathBuf> = fs::read_dir(&st.root).map_err(|e| format!("读撤销目录失败：{e}"))?
            .filter_map(Result::ok)
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false) && !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.path())
            .filter(|p| p.join("manifest.json").is_file())
            .collect();
        dirs.sort();
        let Some(dir) = dirs.pop() else { return Err("没有可撤销的改动".to_string()); };
        let raw = fs::read(dir.join("manifest.json")).map_err(|e| format!("读撤销清单失败：{e}"))?;
        let manifest: Manifest = serde_json::from_slice(&raw).map_err(|e| format!("撤销清单损坏：{e}"))?;
        let mut lines = Vec::with_capacity(manifest.entries.len());
        for entry in manifest.entries.iter().rev() {
            match &entry.blob {
                Some(blob) => {
                    let bytes = fs::read(dir.join(blob)).map_err(|e| format!("读快照失败：{e}"))?;
                    if let Some(parent) = entry.path.parent() { let _ = fs::create_dir_all(parent); }
                    fs::write(&entry.path, bytes).map_err(|e| format!("恢复 {} 失败：{e}", entry.path.display()))?;
                    lines.push(format!("已恢复 {}", entry.path.display()));
                }
                None => {
                    match fs::remove_file(&entry.path) {
                        Ok(()) => lines.push(format!("已删除本轮新建的 {}", entry.path.display())),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => lines.push(format!("本轮新建的 {} 已不在", entry.path.display())),
                        Err(e) => return Err(format!("删除 {} 失败：{e}", entry.path.display())),
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
        st.seq += 1;
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rumi-undo-{name}-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn undo_restores_edited_deleted_and_removes_created() {
        let base = tmp("a");
        let work = base.join("work"); fs::create_dir_all(&work).unwrap();
        let (edited, deleted, created) = (work.join("edited.txt"), work.join("deleted.txt"), work.join("new.txt"));
        fs::write(&edited, "old").unwrap(); fs::write(&deleted, "gone-me").unwrap();
        let u = Undo::new(true, base.join("undo"));
        u.begin_turn();
        u.snapshot(&edited).unwrap(); fs::write(&edited, "new").unwrap();
        u.snapshot(&edited).unwrap(); fs::write(&edited, "newer").unwrap();
        u.snapshot(&deleted).unwrap(); fs::remove_file(&deleted).unwrap();
        u.snapshot(&created).unwrap(); fs::write(&created, "brand new").unwrap();
        u.commit_turn();
        let lines = u.undo_last().unwrap();
        assert_eq!(fs::read_to_string(&edited).unwrap(), "old");
        assert_eq!(fs::read_to_string(&deleted).unwrap(), "gone-me");
        assert!(!created.exists(), "本轮新建的删掉");
        assert_eq!(lines.len(), 3, "三个路径的回执：{lines:?}");
        assert!(u.undo_last().is_err(), "撤过一次就没有了");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disabled_is_a_no_op() {
        let base = tmp("b");
        let f = base.join("x"); fs::write(&f, "keep").unwrap();
        let u = Undo::disabled();
        u.begin_turn(); u.snapshot(&f).unwrap(); fs::write(&f, "changed").unwrap(); u.commit_turn();
        assert!(u.undo_last().is_err());
        assert_eq!(fs::read_to_string(&f).unwrap(), "changed");
        let _ = fs::remove_dir_all(&base);
    }
}
