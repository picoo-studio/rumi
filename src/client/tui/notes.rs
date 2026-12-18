//! Hub 侧笔记读取：详情面板正文与「查无此篇」判定都以 hub 为准。
//!
//! 连远端 hub 时，客户端本机的 `notes/` 里只有规则篇，笔记清单与正文都在 hub 那边；
//! 面板按本地盘读会把这些笔记全判成不存在。所以正文走 `ClientMsg::Note`（action=get）、
//! 清单走 action=list，回执按请求 id 对齐、异步回填，绘制不阻塞。
//! 没连上 hub、回执超时或旧 hub 不认这些请求时，才回落本地盘，行为与从前一致。

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use rumi_core::protocol::ClientMsg;

use super::UiState;

/// 等 hub 回执的上限；超了按本地盘回落，不让面板永远停在「读取中」。
pub(super) const WAIT: Duration = Duration::from_secs(8);

/// 清单保鲜期：过期就重取一次，期间继续用旧清单判定，不让新写的笔记一直被标成查无此篇。
const REFRESH: Duration = Duration::from_secs(60);

/// 打开中的笔记正文静默校验 sha256 的周期。
const BODY_REFRESH: Duration = Duration::from_secs(60);

/// 一条在途请求：id 用来对齐回执，`at` 用来判超时。
struct Req {
    id: String,
    at: Instant,
    offset: usize,
}

impl Req {
    fn new(prefix: &str, offset: usize) -> Self {
        Self {
            id: format!("{prefix}-{}", rumi_core::protocol::nid()),
            at: Instant::now(),
            offset,
        }
    }

    fn expired(&self) -> bool {
        self.at.elapsed() >= WAIT
    }
}

/// 给渲染侧用的只读快照：拿 `Arc` 不复制篇名，也不把借用带进渲染栈。
#[derive(Clone)]
pub(super) struct Snapshot {
    /// 没有 hub 清单可依：按本地盘判定（旧行为）。
    local: bool,
    /// hub 侧完整笔记清单。
    catalog: Option<Arc<super::dictionary::HubCatalog>>,
    fingerprint: u64,
}

impl Snapshot {
    /// `Some(缺失)`：hub 清单说了算；`None`：没有权威清单，按本地盘判定。
    ///
    /// 清单还在路上时返回 `Some(false)`：宁可先不置灰，也别把远端笔记整片标成查无此篇。
    /// 归档篇（`Archive-*`）不在 `list` 回执里，hub 侧 `get` 却读得到，所以不算缺失。
    pub(super) fn missing(&self, name: &str) -> Option<bool> {
        if self.local {
            return None;
        }
        Some(match &self.catalog {
            Some(catalog) => {
                !catalog.names.contains(name) && !crate::note_name::is_archived(name)
            }
            None => false,
        })
    }

    /// 渲染缓存签名的一部分：清单到货、模式切换都要让旧缓存失效。
    pub(super) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

/// TUI 侧的 hub 笔记状态：清单一页页收，正文按面板当前篇名取。
pub(super) struct HubNotes {
    catalog: Option<Arc<super::dictionary::HubCatalog>>,
    /// 分页累积中的笔记与词条；收齐后整体换成 `catalog`。
    partial_notes: Vec<super::dictionary::NoteName>,
    partial_entries: Vec<crate::presentation::glossary::DictEntry>,
    partial_table: Vec<crate::presentation::glossary::DictEntry>,
    generation: u64,
    /// 在途 list 请求。
    list: Option<Req>,
    /// 上一页回执给的下一页 offset。
    next: Option<usize>,
    /// 取不到 hub 清单（没连上 / 旧 hub 不认 / 超时）：回落本地盘。
    local: bool,
    /// 在途正文请求：篇名 + 请求。
    read: Option<(String, Req)>,
    /// 上一份完整清单到手的时刻。
    fetched_at: Option<Instant>,
    fingerprint: u64,
}

impl Default for HubNotes {
    fn default() -> Self {
        // 登录回执到之前按本地盘判定；`on_login` 之后才改走 hub。
        Self {
            catalog: None,
            partial_notes: Vec::new(),
            partial_entries: Vec::new(),
            partial_table: Vec::new(),
            generation: 0,
            list: None,
            next: None,
            local: true,
            read: None,
            fetched_at: None,
            fingerprint: 0,
        }
    }
}

impl HubNotes {
    /// 登录成功（含重连、切链）：旧 hub 的清单与在途请求全部作废，重新向 hub 要。
    pub(super) fn on_login(&mut self) {
        self.catalog = None;
        self.partial_notes.clear();
        self.partial_entries.clear();
        self.partial_table.clear();
        self.list = None;
        self.next = None;
        self.read = None;
        self.fetched_at = None;
        self.local = false;
        self.reseal();
    }

    /// 断链：只丢在途请求。已取到的清单留着当权威，比退回本地盘（远端全缺）准。
    pub(super) fn on_disconnect(&mut self) {
        self.list = None;
        self.read = None;
        self.next = None;
        self.partial_notes.clear();
        self.partial_entries.clear();
        self.partial_table.clear();
        if self.catalog.is_none() {
            self.local = true;
        }
        self.reseal();
    }

    fn reseal(&mut self) {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.local.hash(&mut hasher);
        match &self.catalog {
            Some(catalog) => catalog.generation.hash(&mut hasher),
            None => 0u8.hash(&mut hasher),
        }
        self.fingerprint = hasher.finish();
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            local: self.local,
            catalog: self.catalog.clone(),
            fingerprint: self.fingerprint,
        }
    }

    pub(super) fn catalog(&self) -> Option<Arc<super::dictionary::HubCatalog>> {
        self.catalog.clone()
    }

    /// hub 清单里有没有这一篇（给正文里的笔记链接认名字用）。
    pub(super) fn has(&self, name: &str) -> bool {
        self.catalog
            .as_ref()
            .is_some_and(|catalog| catalog.names.contains(name))
    }
}

/// 反引号里的文字当笔记名：整名才认，去掉 `.md` 后缀。
pub(super) fn note_stem(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.strip_suffix(".md").unwrap_or(text))
}

impl UiState {
    /// 反引号里精确命中的笔记全名：本地索引先认，hub 清单再认。
    /// 远端 hub 时本地盘里只有规则篇，只看本地索引的话远端笔记根本挂不上链接。
    pub(super) fn note_named(&self, text: &str) -> Option<String> {
        if let Some(name) = self.dictionary.note_named(text) {
            return Some(name.to_string());
        }
        let stem = note_stem(text)?;
        self.hub_notes.has(stem).then(|| stem.to_string())
    }
}

/// 每轮事件循环前调一次：把该发的请求发出去、把超时的请求落回本地盘。
/// 返回 `true` 表示状态变了，调用方需要重绘。
pub(super) fn sync(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    sync_with(ui, net, &crate::agent::tools::note::notes_dir())
}

/// 同 [`sync`]，本地回落读哪份笔记目录由调用方给（测试用临时目录）。
pub(super) fn sync_with(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &Path,
) -> bool {
    let before = ui.hub_notes.fingerprint;
    sync_names(ui, net);
    let changed = sync_body(ui, net, notes);
    changed || ui.hub_notes.fingerprint != before
}

fn sync_names(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let hub = &mut ui.hub_notes;
    if hub.local {
        return;
    }
    // 已有清单且没过期：不动。
    if hub.catalog.is_some() && hub.fetched_at.is_some_and(|at| at.elapsed() < REFRESH) {
        return;
    }
    if let Some(req) = &hub.list {
        if !req.expired() {
            return;
        }
        // 旧 hub 不认这个请求、或者回执丢了：别每帧重发。
        hub.list = None;
        hub.next = None;
        hub.partial_notes.clear();
        hub.partial_entries.clear();
        hub.partial_table.clear();
        if hub.catalog.is_some() {
            // 手里有旧清单：留着当权威，等保鲜期过了再试。
            hub.fetched_at = Some(Instant::now());
        } else {
            hub.local = true;
            hub.reseal();
        }
        return;
    }
    let Some(net) = net else {
        hub.local = true;
        hub.reseal();
        return;
    };
    let offset = hub.next.unwrap_or(0);
    let req = Req::new("tui-note-list", offset);
    let sent = net.try_send(ClientMsg::Note {
        id: req.id.clone(),
        action: "list".into(),
        args: json!({ "action": "list", "offset": offset }),
    });
    hub.list = Some(req);
    if sent.is_err() {
        // 发送队列满了：这轮先不发，下轮再试，不直接判成没 hub。
        hub.list = None;
    }
}

fn sync_body(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, notes: &Path) -> bool {
    let Some(name) = ui.detail.note_name().map(str::to_string) else {
        ui.hub_notes.read = None;
        return false;
    };
    let refreshing = ui.detail.has_note(&name);
    if refreshing && !ui.detail.note_needs_refresh(&name, BODY_REFRESH) {
        ui.hub_notes.read = None;
        return false;
    }
    if let Some((pending, req)) = &ui.hub_notes.read {
        if pending == &name {
            if !req.expired() {
                return false;
            }
            ui.hub_notes.read = None;
            if refreshing {
                return false;
            }
            fall_back(ui, &name, "Hub 迟迟没有回执笔记正文", notes);
            return true;
        }
        ui.hub_notes.read = None;
    }
    let Some(net) = net else {
        if refreshing {
            return false;
        }
        fall_back(ui, &name, "", notes);
        return true;
    };
    let req = Req::new("tui-note-get", 0);
    let sent = net.try_send(ClientMsg::Note {
        id: req.id.clone(),
        action: "get".into(),
        args: json!({ "action": "get", "name": name }),
    });
    if sent.is_err() {
        if refreshing {
            return false;
        }
        fall_back(ui, &name, "笔记请求没能发出去", notes);
        return true;
    }
    ui.hub_notes.read = Some((name, req));
    false
}

/// hub 读不到时回落本地盘：没连上 hub、请求发不出去、回执超时或 hub 明确说读不了。
/// 本机 hub 与本进程同数据目录，走这条路读到的就是同一份文件。
fn fall_back(ui: &mut UiState, name: &str, why: &str, notes: &Path) {
    let content = crate::agent::tools::note::read_note(notes, name)
        .map(|(_, text)| text)
        .map_err(|error| {
            if why.is_empty() {
                error
            } else {
                format!("{why}；本地回落也没读到：{error}")
            }
        });
    ui.detail.set_note(name, content);
}

/// 处理一条 `ServerMsg::NoteResult`；不是本模块发的请求返回 `false`，调用方照旧忽略。
pub(super) fn apply_result(
    ui: &mut UiState,
    id: &str,
    result: Option<Value>,
    error: Option<String>,
) -> bool {
    apply_result_with(
        ui,
        id,
        result,
        error,
        &crate::agent::tools::note::notes_dir(),
    )
}

/// 同 [`apply_result`]，本地回落读哪份笔记目录由调用方给（测试用临时目录）。
pub(super) fn apply_result_with(
    ui: &mut UiState,
    id: &str,
    result: Option<Value>,
    error: Option<String>,
    notes: &Path,
) -> bool {
    if ui
        .hub_notes
        .read
        .as_ref()
        .is_some_and(|(_, req)| req.id == id)
    {
        let Some((name, _)) = ui.hub_notes.read.take() else {
            return false;
        };
        let refreshing = ui.detail.has_note(&name);
        if refreshing && error.as_deref().is_some_and(hub_unreachable) {
            return true;
        }
        let sha256 = result
            .as_ref()
            .and_then(|value| value.get("sha256"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let content = match error {
            Some(message) if hub_unreachable(&message) => {
                crate::agent::tools::note::read_note(notes, &name)
                    .map(|(_, text)| text)
                    .map_err(|local| format!("{message}；本地回落也没读到：{local}"))
            }
            // hub 说没有就是没有，不再回落本地盘，免得把「查无此篇」盖掉。
            Some(message) => Err(message),
            None => result
                .as_ref()
                .and_then(|value| value.get("content"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| "Hub 回执里没有笔记正文".to_string()),
        };
        let _ = ui.detail.set_note_with_sha(&name, content, sha256);
        return true;
    }
    if ui.hub_notes.list.as_ref().is_some_and(|req| req.id == id) {
        let Some(req) = ui.hub_notes.list.take() else {
            return false;
        };
        if error.is_some() {
            ui.hub_notes.partial_notes.clear();
            ui.hub_notes.partial_entries.clear();
            ui.hub_notes.partial_table.clear();
            ui.hub_notes.next = None;
            if ui.hub_notes.catalog.is_some() {
                // 刷新失败：旧清单继续作数，等保鲜期过了再试。
                ui.hub_notes.fetched_at = Some(Instant::now());
            } else {
                ui.hub_notes.local = true;
                ui.hub_notes.reseal();
            }
            return true;
        }
        let value = result.unwrap_or_else(|| json!({}));
        if let Some(items) = value.get("notes").and_then(Value::as_array) {
            for item in items {
                if let Some((note, entry)) = super::dictionary::parse_hub_item(item) {
                    ui.hub_notes.partial_notes.push(note);
                    if let Some(entry) = entry {
                        ui.hub_notes.partial_entries.push(entry);
                    }
                }
            }
        }
        ui.hub_notes
            .partial_table
            .extend(super::dictionary::parse_hub_table(
                value.get("dictionary_entries"),
            ));
        // offset 不前进就当收齐，避免坏回执把分页拖成死循环。
        match value.get("next_offset").and_then(Value::as_u64) {
            Some(next) if next as usize > req.offset => ui.hub_notes.next = Some(next as usize),
            _ => {
                ui.hub_notes.next = None;
                ui.hub_notes.generation = ui.hub_notes.generation.wrapping_add(1);
                let notes = std::mem::take(&mut ui.hub_notes.partial_notes);
                let names = notes.iter().map(|note| note.name.clone()).collect();
                ui.hub_notes.catalog = Some(Arc::new(super::dictionary::HubCatalog {
                    generation: ui.hub_notes.generation,
                    names,
                    notes,
                    entries: std::mem::take(&mut ui.hub_notes.partial_entries),
                    table: std::mem::take(&mut ui.hub_notes.partial_table),
                }));
                ui.hub_notes.fetched_at = Some(Instant::now());
            }
        }
        ui.hub_notes.reseal();
        return true;
    }
    false
}

/// hub 的报错是「读不到」而不是「没有这篇」：这类才回落本地盘。
fn hub_unreachable(error: &str) -> bool {
    [
        "连接 Hub 失败",
        "Hub 已断开",
        "Hub 未确认",
        "Hub 登录读取失败",
        "读取笔记目录失败",
        "获取笔记读锁失败",
    ]
    .iter()
    .any(|token| error.contains(token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::{detail, state};
    use rumi_core::protocol::ServerMsg;

    fn channel() -> (mpsc::Sender<ClientMsg>, mpsc::Receiver<ClientMsg>) {
        mpsc::channel(16)
    }

    fn list_reply(id: &str, names: &[&str], next: Option<usize>) -> ServerMsg {
        ServerMsg::NoteResult {
            id: id.to_string(),
            result: Some(json!({
                "count": names.len(),
                "total": names.len(),
                "next_offset": next,
                "notes": names.iter().map(|name| json!({ "name": format!("{name}.md") })).collect::<Vec<_>>(),
            })),
            error: None,
        }
    }

    /// 取走这一轮发出的请求里 action 为 `want` 的那条（清单与正文可能同轮都发）。
    fn take_request(rx: &mut mpsc::Receiver<ClientMsg>, want: &str) -> (String, Value) {
        let mut found = None;
        while let Ok(msg) = rx.try_recv() {
            if let ClientMsg::Note { id, action, args } = msg {
                if action == want {
                    found = Some((id, args));
                }
            }
        }
        found.unwrap_or_else(|| panic!("应发出 action={want} 的请求"))
    }

    fn get_reply(id: &str, content: &str) -> ServerMsg {
        ServerMsg::NoteResult {
            id: id.to_string(),
            result: Some(json!({ "name": "P-远端.md", "content": content })),
            error: None,
        }
    }

    /// 远端 hub：面板展开笔记时走 hub 取正文，本地盘上没有这篇也读得到。
    #[tokio::test]
    async fn remote_note_body_comes_from_hub() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, mut rx) = channel();
        detail::open_note(&mut ui, "P-远端");

        sync(&mut ui, Some(&tx));
        let (id, args) = take_request(&mut rx, "get");
        assert_eq!(args["name"], "P-远端");
        assert!(!ui.detail.has_note("P-远端"), "回执前不落本地盘");

        // 同一篇不重复发。
        assert!(!sync(&mut ui, Some(&tx)));
        assert!(rx.try_recv().is_err(), "在途请求不该重发");

        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = get_reply(&id, "远端正文")
        else {
            unreachable!()
        };
        assert!(apply_result(&mut ui, &rid, result, error));
        assert_eq!(
            ui.detail
                .note_result("P-远端")
                .and_then(|result| result.as_ref().ok().map(String::as_str)),
            Some("远端正文"),
            "面板正文应来自 hub"
        );
        assert!(rx.try_recv().is_err(), "读到正文后不再请求");
    }

    /// 缺失判定以 hub 清单为准：远端有的不置灰，远端没有的才判缺失。
    #[tokio::test]
    async fn missing_verdict_follows_hub_list() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, mut rx) = channel();
        sync(&mut ui, Some(&tx));
        let (id, _) = take_request(&mut rx, "list");
        // 清单在路上：不下结论。
        assert_eq!(ui.hub_notes.snapshot().missing("P-远端"), Some(false));

        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = list_reply(&id, &["R-Rumi-口味", "P-远端"], None)
        else {
            unreachable!()
        };
        assert!(apply_result(&mut ui, &rid, result, error));
        let snapshot = ui.hub_notes.snapshot();
        assert_eq!(snapshot.missing("P-远端"), Some(false), "hub 有这篇");
        assert_eq!(snapshot.missing("P-查无此篇"), Some(true), "hub 没有这篇");
        assert_eq!(
            snapshot.missing("Archive-旧账"),
            Some(false),
            "归档篇不判缺失"
        );
        assert!(rx.try_recv().is_err(), "清单收齐后不再分页");
    }

    /// 分页清单要收齐才下结论。
    #[tokio::test]
    async fn paged_list_is_collected_before_judging() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, mut rx) = channel();
        sync(&mut ui, Some(&tx));
        let (id, _) = take_request(&mut rx, "list");
        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = list_reply(&id, &["P-一"], Some(1))
        else {
            unreachable!()
        };
        apply_result(&mut ui, &rid, result, error);
        assert!(ui.hub_notes.catalog.is_none(), "还有下一页，清单不算数");
        sync(&mut ui, Some(&tx));
        let (id, args) = take_request(&mut rx, "list");
        assert_eq!(args["offset"], 1);
        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = list_reply(&id, &["P-二"], None)
        else {
            unreachable!()
        };
        apply_result(&mut ui, &rid, result, error);
        let snapshot = ui.hub_notes.snapshot();
        assert_eq!(snapshot.missing("P-一"), Some(false));
        assert_eq!(snapshot.missing("P-二"), Some(false));
        assert_eq!(snapshot.missing("P-三"), Some(true));
    }

    /// 没连上 hub：判定与正文都回落本地盘，行为不回退。
    #[tokio::test]
    async fn local_fallback_without_hub() {
        let mut ui = state::bare("tester");
        let dir = std::env::temp_dir().join(format!("rumi-tui-notes-{}", std::process::id()));
        let notes = dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("P-本地.md"), "本地正文").unwrap();

        let snapshot = ui.hub_notes.snapshot();
        assert_eq!(
            snapshot.missing("P-远端"),
            None,
            "没有 hub 清单时按本地盘判定"
        );

        detail::open_note(&mut ui, "P-本地");
        sync_with(&mut ui, None, &notes);
        assert_eq!(
            ui.detail
                .note_result("P-本地")
                .and_then(|result| result.as_ref().ok().map(String::as_str)),
            Some("本地正文"),
            "没连 hub 时照旧读本地盘"
        );

        // 本地盘上没有的篇名照旧报错，不假装读到了。
        detail::open_note(&mut ui, "P-查无此篇");
        sync_with(&mut ui, None, &notes);
        assert!(ui.detail.has_note("P-查无此篇"));
        let error = ui
            .detail
            .note_result("P-查无此篇")
            .and_then(|result| result.as_ref().err())
            .expect("回落路径要给结论");
        assert!(error.contains("笔记不存在"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// hub 说读不到（不是没有这篇）时也回落本地盘。
    #[tokio::test]
    async fn hub_read_failure_falls_back_to_disk() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let dir = std::env::temp_dir().join(format!("rumi-tui-notes-hub-{}", std::process::id()));
        let notes = dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("P-本地.md"), "本地正文").unwrap();
        let (tx, mut rx) = channel();
        detail::open_note(&mut ui, "P-本地");
        sync_with(&mut ui, Some(&tx), &notes);
        let (id, _) = take_request(&mut rx, "get");
        assert!(apply_result_with(
            &mut ui,
            &id,
            None,
            Some("获取笔记读锁失败：别的进程在写".to_string()),
            &notes
        ));
        assert_eq!(
            ui.detail
                .note_result("P-本地")
                .and_then(|result| result.as_ref().ok().map(String::as_str)),
            Some("本地正文")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// hub 明确说没有这篇：不回落本地盘，直接把 hub 的结论摆出来。
    #[tokio::test]
    async fn hub_missing_note_is_not_masked_by_disk() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let dir = std::env::temp_dir().join(format!("rumi-tui-notes-miss-{}", std::process::id()));
        let notes = dir.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("P-本地.md"), "本地正文").unwrap();
        let (tx, mut rx) = channel();
        detail::open_note(&mut ui, "P-本地");
        sync_with(&mut ui, Some(&tx), &notes);
        let (id, _) = take_request(&mut rx, "get");
        assert!(apply_result_with(
            &mut ui,
            &id,
            None,
            Some("笔记不存在：P-本地.md".to_string()),
            &notes
        ));
        let error = ui
            .detail
            .note_result("P-本地")
            .and_then(|result| result.as_ref().err())
            .expect("hub 的结论要落到面板上");
        assert!(error.contains("笔记不存在"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// hub 回执超时：落回本地盘，不让面板永远停在「读取中」。
    #[tokio::test]
    async fn hub_timeout_falls_back_to_disk() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, _rx) = channel();
        detail::open_note(&mut ui, "P-远端");
        sync(&mut ui, Some(&tx));
        let (_, req) = ui.hub_notes.read.as_ref().expect("应有在途请求");
        let mut expired = Req::new("tui-note-get", 0);
        expired.id = req.id.clone();
        expired.at = Instant::now() - WAIT - Duration::from_secs(1);
        ui.hub_notes.read = Some(("P-远端".to_string(), expired));
        assert!(sync(&mut ui, Some(&tx)));
        assert!(ui.detail.has_note("P-远端"), "超时要给结论");
        assert!(ui.hub_notes.read.is_none());
    }

    /// 清单保鲜期过了要重取；重取期间旧清单继续作数，新写的笔记不会闪一下「查无此篇」。
    #[tokio::test]
    async fn stale_list_is_refreshed_without_dropping_verdicts() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, mut rx) = channel();
        sync(&mut ui, Some(&tx));
        let (id, _) = take_request(&mut rx, "list");
        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = list_reply(&id, &["P-旧"], None)
        else {
            unreachable!()
        };
        apply_result(&mut ui, &rid, result, error);
        ui.hub_notes.fetched_at = Some(Instant::now() - REFRESH - Duration::from_secs(1));

        sync(&mut ui, Some(&tx));
        let (id, _) = take_request(&mut rx, "list");
        assert_eq!(
            ui.hub_notes.snapshot().missing("P-旧"),
            Some(false),
            "刷新在途时旧清单仍作数"
        );
        let ServerMsg::NoteResult {
            id: rid,
            result,
            error,
        } = list_reply(&id, &["P-旧", "P-新"], None)
        else {
            unreachable!()
        };
        apply_result(&mut ui, &rid, result, error);
        assert_eq!(ui.hub_notes.snapshot().missing("P-新"), Some(false));
    }

    /// 别的请求 id 的回执不误收。
    #[test]
    fn unrelated_result_is_ignored() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        assert!(!apply_result(&mut ui, "别人的 id", Some(json!({})), None));
    }
    /// 清单回执里的 hint / entry / 旧表格都进入 TUI 词典投影，不再只看本机盘。
    #[tokio::test]
    async fn hub_list_metadata_builds_dictionary_catalog() {
        let mut ui = state::bare("tester");
        ui.hub_notes.on_login();
        let (tx, mut rx) = channel();
        sync(&mut ui, Some(&tx));
        let (id, _) = take_request(&mut rx, "list");
        let reply = ServerMsg::NoteResult {
            id: id.clone(),
            result: Some(json!({
                "count": 2,
                "total": 2,
                "next_offset": null,
                "notes": [
                    {"name": "P-远端.md", "mtime": 1_700_000_000u64, "hint": "远端摘要"},
                    {"name": "R-规则.md", "entry": {
                        "term": "规则",
                        "definition": "规则定义",
                        "source": "规则摘要",
                        "registered": "2026-12-18",
                        "link": null
                    }}
                ],
                "dictionary_entries": [{
                    "term": "旧词",
                    "definition": "旧定义",
                    "source": "手工",
                    "registered": "2026-01-01",
                    "link": null
                }]
            })),
            error: None,
        };
        let ServerMsg::NoteResult { result, error, .. } = reply else {
            unreachable!()
        };
        assert!(apply_result(&mut ui, &id, result, error));
        let catalog = ui.hub_notes.catalog().expect("清单收齐");
        assert!(catalog.names.contains("P-远端"));
        assert_eq!(catalog.notes[0].hint.as_deref(), Some("远端摘要"));
        assert!(catalog.notes[0].mtime.is_some());
        assert_eq!(catalog.entries.len(), 1);
        assert_eq!(catalog.entries[0].term, "规则");
        assert_eq!(catalog.table.len(), 1);
        assert_eq!(catalog.table[0].term, "旧词");
        assert_eq!(ui.hub_notes.snapshot().missing("P-远端"), Some(false));
    }

}
