//! `/hub`：列候选、切 hub、切完写回 prefer-hub.json。
//!
//! 切换只换地址与口令：目标链仍交给 `spawn_boot`，逐跳与终止语义不改。
//! 切换失败留在原 hub 并说清原因，不静默降级到链上的下一跳。

use super::*;
use crate::client::device::{HubCandidate, DEFAULT_HUB_PORT};
use std::collections::HashMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USAGE: &str = "用法 /hub（列候选）或 /hub <序号|host[:port]>（切过去）";
const NO_CURRENT_HUB: &str = "还没连上 hub，读不到候选";

/// 一跳的 TCP connect 超时：只判端口通不通，300–500ms 之间。
const PEEK_TIMEOUT: Duration = Duration::from_millis(400);

/// 已登记、正在连的一次切换：连上才把候选链换成新的，连不上原链不动。
pub(super) struct HubSwitch {
    pub(super) chain: Vec<HubCandidate>,
}

impl HubSwitch {
    /// 本次切换的目标地址（新链链首）。
    pub(super) fn label(&self) -> String {
        self.chain
            .first()
            .map(HubCandidate::label)
            .unwrap_or_default()
    }
}

/// 一跳的可达性：只有三档。端口通不等于过鉴权，所以不写「可用」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    Online,
    Offline,
    TokenUnverified,
}

impl Reach {
    fn label(self) -> &'static str {
        match self {
            Reach::Online => "在线",
            Reach::Offline => "离线",
            Reach::TokenUnverified => "口令未验",
        }
    }
}

/// `/hub` 的懒探测缓存：后台线程写，下一次 `/hub` 读来显示。只在内存，不碰 prefer-hub.json。
#[derive(Default, Clone)]
pub(super) struct HubPeek {
    /// 后台探测在跑：同时只起一个线程，主循环不等。
    running: bool,
    /// `host:port` → 端口通不通；没探过就没有这一条（不编状态）。
    reach: HashMap<String, bool>,
}

impl HubPeek {
    fn reach_of(&self, host: &str, port: u16) -> Option<bool> {
        self.reach.get(&endpoint(host, port)).copied()
    }
}

/// `/hub` 列表：当前候选链在前，再补最近成功连过、链上没有的服务器（按地址去重）。
pub(super) fn available_servers(ui: &UiState) -> Vec<HubCandidate> {
    let mut servers = ui.hub_chain.clone();
    for recent in &ui.hub_history {
        if !servers.iter().any(|known| same_endpoint(known, recent)) {
            servers.push(recent.clone());
        }
    }
    servers
}

fn same_endpoint(a: &HubCandidate, b: &HubCandidate) -> bool {
    a.port == b.port && a.host.eq_ignore_ascii_case(&b.host)
}

/// `/hub` 无参：当前连接与链首 → 可切换服务器（候选链＋最近连过）→ 已配置 fallback。
/// 可达性读的是上一轮后台探测的缓存；本次 `/hub` 之后再去刷新，主循环不等。
pub(super) fn report(ui: &UiState) -> String {
    let peek = ui
        .hub_peek
        .lock()
        .map(|peek| peek.clone())
        .unwrap_or_default();
    let servers = available_servers(ui);
    let pending = servers
        .iter()
        .any(|candidate| chain_reach(&peek, candidate).is_none());
    let mut lines = vec!["## Hub 状态\n\n### 当前 Hub".to_string()];
    let current = connected_candidate(ui);
    if let Some(current) = current {
        lines.push(format!("- 已连接：{}", candidate_status(&peek, current)));
    } else if ui.hub_chain.is_empty() {
        lines.push(format!("- {NO_CURRENT_HUB}"));
    } else {
        lines.push("- 尚未连接 Hub".into());
    }
    if let Some(head) = ui.hub_chain.first().filter(|head| Some(*head) != current) {
        lines.push(format!("- 候选链首：{}", candidate_status(&peek, head)));
    }
    lines.push(format!("- 候选链：{} 跳", ui.hub_chain.len()));
    if ui.hub_explicit {
        lines.push("- 显式 `--host` 启动：不读写 `prefer-hub.json`".into());
    }
    lines.push(format!("\n### 可切换服务器（{} 个）", servers.len()));
    if servers.is_empty() {
        lines.push("- 还没有可切换的服务器".into());
    }
    for (index, candidate) in servers.iter().enumerate() {
        let role = if Some(index) == ui.hub_connected_index {
            " · 当前"
        } else if index < ui.hub_chain.len() {
            if index == 0 {
                " · 首选"
            } else {
                " · fallback"
            }
        } else {
            " · 最近连过"
        };
        lines.push(format!(
            "- {}｜{}{}",
            index + 1,
            candidate_status(&peek, candidate),
            role
        ));
    }
    lines.push(format!(
        "\n### 已配置 fallback（{} 跳）",
        ui.hub_chain.len().saturating_sub(1)
    ));
    for (index, candidate) in ui.hub_chain.iter().enumerate().skip(1) {
        lines.push(format!(
            "- 候选 {index}：{}",
            candidate_status(&peek, candidate)
        ));
    }
    if ui.hub_chain.len() <= 1 {
        lines.push("- 没有 fallback 候选".into());
    }
    lines.push("\n### 探测与状态口径".into());
    lines.push(
        match (peek.running, pending) {
            (true, true) => "- 后台探测进行中，尚有结果未返回。",
            (true, false) => "- 后台探测进行中，当前显示上次结果。",
            (false, true) => "- 尚有探测结果未返回；本次查看会发起后台探测。",
            (false, false) => "- 当前显示上次探测结果；本次查看会在后台刷新。",
        }
        .into(),
    );
    lines.push("- 再运行 `/hub` 查看更新；没有结果时不判在线或离线。".into());
    lines.push("- **在线**：TCP 端口通。**离线**：端口连不上或超时。端口通不等于鉴权通过。".into());
    lines.push("- **口令未验**：端口通，但该候选未配置口令。".into());
    lines.push(
        "\n## Hub 用法\n\n\
         - `/hub`：查看当前 Hub、可切换服务器及探测结果。\n\
         - `/hub <序号>`：切换到上面列表里对应编号的服务器。\n\
         - `/hub <host[:port]>`：切换 Hub；IPv6 指定端口时用 `[addr]:port`。"
            .into(),
    );
    lines.join("\n")
}

fn candidate_status(peek: &HubPeek, candidate: &HubCandidate) -> String {
    format!(
        "`{}`{}",
        candidate.label(),
        paren(chain_reach(peek, candidate), &candidate.token)
    )
}

fn connected_candidate(ui: &UiState) -> Option<&HubCandidate> {
    ui.hub_connected_index.and_then(|i| ui.hub_chain.get(i))
}

/// 链上一跳的三档状态：连不上是事实先报离线；端口通但链上没口令只报「口令未验」。
fn chain_reach(peek: &HubPeek, candidate: &HubCandidate) -> Option<Reach> {
    let reachable = peek.reach_of(&candidate.host, candidate.port)?;
    Some(if !reachable {
        Reach::Offline
    } else if candidate.token.trim().is_empty() {
        Reach::TokenUnverified
    } else {
        Reach::Online
    })
}

/// 口令只说有无；探过的再带上三档状态之一，没探过就只写口令，不编第四档。
fn paren(status: Option<Reach>, token: &str) -> String {
    match status {
        Some(reach) => format!("（口令{}·{}）", has_token(token), reach.label()),
        None => format!("（口令{}）", has_token(token)),
    }
}

/// 本轮要测的 (host, port)：候选链每一跳，按地址去重。
pub(super) fn peek_targets(chain: &[HubCandidate]) -> Vec<(String, u16)> {
    let mut targets: Vec<(String, u16)> = Vec::new();
    for hop in chain {
        if !targets
            .iter()
            .any(|(known, known_port)| known.eq_ignore_ascii_case(&hop.host) && *known_port == hop.port)
        {
            targets.push((hop.host.clone(), hop.port));
        }
    }
    targets
}

fn endpoint(host: &str, port: u16) -> String {
    format!("{host}:{port}").to_ascii_lowercase()
}

/// 一次 TCP connect：只判端口通不通，不握手、不发 token；连不上或超时就记不通。
pub(super) fn probe_port(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
}

/// `/hub` 触发的懒探测：每跳 TCP connect 都在后台线程做，
/// 结果写进 `HubPeek` 由下一次 `/hub` 显示；主循环只加一次锁、起一个线程。
pub(super) fn start_peek(peek: &Arc<Mutex<HubPeek>>, servers: &[HubCandidate]) {
    let Ok(mut cache) = peek.lock() else {
        return;
    };
    if cache.running {
        return;
    }
    cache.running = true;
    drop(cache);
    let cache = Arc::clone(peek);
    let servers = servers.to_vec();
    let spawned = std::thread::Builder::new()
        .name("hub-peek".into())
        .spawn(move || {
            let _done = RunFlag(Arc::clone(&cache));
            let mut reach = HashMap::new();
            for (host, port) in peek_targets(&servers) {
                let reachable = probe_port(&host, port, PEEK_TIMEOUT);
                reach.insert(endpoint(&host, port), reachable);
            }
            if let Ok(mut cache) = cache.lock() {
                cache.reach = reach;
            }
        });
    if spawned.is_err() {
        if let Ok(mut cache) = peek.lock() {
            cache.running = false;
        }
    }
}

/// 线程退出（含 panic）都把 running 复位，否则探测只会跑一次。
struct RunFlag(Arc<Mutex<HubPeek>>);

impl Drop for RunFlag {
    fn drop(&mut self) {
        if let Ok(mut cache) = self.0.lock() {
            cache.running = false;
        }
    }
}

fn has_token(token: &str) -> &'static str {
    if token.trim().is_empty() {
        "无"
    } else {
        "有"
    }
}

/// `/hub` 的入口：无参列候选，带参只是登记目标，真正切换在主循环里做。
pub(super) fn command(ui: &mut UiState, arg: &str) {
    let arg = arg.trim();
    if arg.is_empty() {
        let servers = available_servers(ui);
        let text = report(ui);
        ui.toast = match connected_candidate(ui).or_else(|| ui.hub_chain.first()) {
            Some(current) => format!(
                "当前 {}，可切换服务器 {} 个（明细见上）",
                current.label(),
                servers.len()
            ),
            None => NO_CURRENT_HUB.into(),
        };
        say(ui, text);
        // 本次只显示上一轮的缓存：端口探测在后台，下一次 `/hub` 才看到新结果。
        start_peek(&ui.hub_peek, &servers);
        return;
    }
    if ui.hub_switch.is_some() {
        ui.toast = "上一次切换还没回执，等它连上再说".into();
        return;
    }
    if ui.busy {
        ui.toast = "还在连接，先让这次连完".into();
        return;
    }
    let target = match resolve_target(ui, arg) {
        Ok(target) => target,
        Err(why) => {
            ui.toast = why;
            return;
        }
    };
    if connected_candidate(ui) == Some(&target) {
        ui.toast = format!(
            "已经连着 {}（口令{}）",
            target.label(),
            has_token(&target.token)
        );
        return;
    }
    ui.toast = format!("正在切到 {}", target.label());
    ui.hub_switch = Some(target);
}

/// 把 `/hub` 的参数解析成目标：纯数字按服务器列表的编号取，其余按 host[:port] 解析。
fn resolve_target(ui: &UiState, arg: &str) -> Result<HubCandidate, String> {
    if arg.chars().all(|ch| ch.is_ascii_digit()) {
        let servers = available_servers(ui);
        let number = arg
            .parse::<usize>()
            .map_err(|_| format!("服务器序号不对：{arg}（当前 {} 个）", servers.len()))?;
        if number == 0 || number > servers.len() {
            return Err(if servers.is_empty() {
                "服务器列表是空的，没有可选的序号".into()
            } else {
                format!("服务器序号超出范围：{number}（当前 1-{}）", servers.len())
            });
        }
        return Ok(servers[number - 1].clone());
    }
    let (host, port) = parse_target(arg)?;
    let Some(data) = crate::data_dir() else {
        return Err("不知道 rumi 数据目录，切不了 hub".into());
    };
    Ok(candidate_for(data, &ui.hub_chain, &ui.hub_history, &host, port))
}

/// 连上之后把当前服务器记入本机历史，刷新 `/hub` 列表；写盘失败只记日志，不影响连接。
pub(super) fn remember_connected(ui: &mut UiState, data: &std::path::Path) {
    let Some(connected) = ui
        .hub_connected_index
        .and_then(|index| ui.hub_chain.get(index))
        .cloned()
    else {
        return;
    };
    match crate::client::device::record_hub_history(data, &connected) {
        Ok(history) => ui.hub_history = history,
        Err(error) => {
            crate::log_err(data, &format!("记录 hub 连接历史失败: {error}"));
        }
    }
}

/// 解析 `/hub` 的参数：`host`、`host:port`，IPv6 用 `[addr]:port`（裸 IPv6 当 host 认）。
/// 写法非法就地报用法，不猜。
pub(super) fn parse_target(arg: &str) -> Result<(String, Option<u16>), String> {
    let raw = arg.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) || raw.contains('/') {
        return Err(USAGE.into());
    }
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(|| USAGE.to_string())?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!("{USAGE} · IPv6 地址不对：{raw}"));
        }
        let port = if tail.is_empty() {
            None
        } else {
            let text = tail.strip_prefix(':').ok_or_else(|| USAGE.to_string())?;
            Some(parse_port(raw, text)?)
        };
        (host.to_string(), port)
    } else if raw.matches(':').count() == 1 {
        let (host, text) = raw.rsplit_once(':').expect("one colon");
        (host.to_string(), Some(parse_port(raw, text)?))
    } else {
        // 0 个冒号＝host；多于 1 个＝裸 IPv6，端口按候选链或默认值补。
        (raw.to_string(), None)
    };
    if !crate::client::device::valid_hub_host(&host) {
        return Err(format!("{USAGE} · host 只认主机名或 IP：{host}"));
    }
    Ok((host, port))
}

fn parse_port(raw: &str, text: &str) -> Result<u16, String> {
    match text.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("端口不对（1-65535）：{raw}")),
    }
}

/// 目标地址的完整候选：端口缺省沿用链上或历史里同主机的写法，口令沿用 prefer-hub.json／hub.token 的现有口径。
/// 曾连过的地址优先复用它当时的口令；都对不上就用当前口令——切本机 hub 时 ensure_hub 仍按本机口令鉴权。
pub(super) fn candidate_for(
    data: &std::path::Path,
    chain: &[HubCandidate],
    history: &[HubCandidate],
    host: &str,
    port: Option<u16>,
) -> HubCandidate {
    let same_host = |known: &&HubCandidate| known.host.eq_ignore_ascii_case(host);
    let port = port
        .or_else(|| chain.iter().find(same_host).map(|known| known.port))
        .or_else(|| history.iter().find(same_host).map(|known| known.port))
        .unwrap_or(DEFAULT_HUB_PORT);
    if let Some(known) = chain
        .iter()
        .find(|known| known.host.eq_ignore_ascii_case(host) && known.port == port)
    {
        return known.clone();
    }
    if crate::client::device::is_loopback_host(host) {
        if let Some(token) = crate::client::device::local_hub_token(data) {
            return HubCandidate {
                host: host.to_string(),
                port,
                token,
            };
        }
    }
    if let Some(known) = history
        .iter()
        .find(|known| known.host.eq_ignore_ascii_case(host) && known.port == port)
    {
        return known.clone();
    }
    let token = chain
        .first()
        .map(|known| known.token.clone())
        .unwrap_or_default();
    crate::client::device::hub_candidates(data, host, port, &token)
        .into_iter()
        .next()
        .unwrap_or_else(|| HubCandidate {
            host: host.to_string(),
            port,
            token,
        })
}

/// 切换成功后写回 prefer-hub.json，并把「写没写、该改哪一处」说明白。
pub(super) fn after_switch(
    data: &std::path::Path,
    chain: &[HubCandidate],
    explicit: bool,
) -> String {
    let Some(target) = chain.first() else {
        return "已切到新 hub".into();
    };
    let label = target.label();
    if explicit {
        return format!("已切到 {label} · 显式 --host 启动，不写 prefer-hub.json");
    }
    if crate::config::section(data, crate::config::PREFER_HUB).is_some() {
        return format!(
            "已切到 {label} · {} 的 prefer_hub 节优先，改那处才生效，prefer-hub.json 未写",
            crate::config::CONFIG_FILE
        );
    }
    match crate::client::device::save_preferred_hub(data, &target.host, target.port, &target.token)
    {
        Ok(()) => format!("已切到 {label} · 已写回 prefer-hub.json"),
        Err(error) => format!("已切到 {label} · 写回 prefer-hub.json 失败：{error}"),
    }
}

/// 换 hub 前清本机缓存：气泡、任务／cron／笔记页、设备与执行端都属旧 hub。
pub(super) fn clear_cache(ui: &mut UiState) {
    super::commands::restore_pending_sends(ui);
    ui.bubbles.clear();
    ui.peers.clear();
    ui.devices.clear();
    ui.agents.clear();
    ui.backends.clear();
    ui.chat_epoch.clear();
    ui.task_pool = None;
    ui.conn_error = None;
    ui.notice_open.clear();
    ui.notice_focus = None;
    ui.selection_anchor = None;
    ui.selection_end = None;
    ui.detail.selection_anchor = None;
    ui.detail.selection_end = None;
    ui.progress = Default::default();
    ui.transcript_cache = Default::default();
    // 任务快照是旧 hub 的，切完不留。
    ui.task_records.clear();
    ui.scroll = 0;
    ui.follow = true;
}

fn say(ui: &mut UiState, text: String) {
    ui.bubbles.push(super::reconnect::sys_bubble(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-tui-hub-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn candidate(host: &str, port: u16, token: &str) -> HubCandidate {
        HubCandidate {
            host: host.into(),
            port,
            token: token.into(),
        }
    }

    /// 预置缓存：`reach` 是 (host, port, 端口通不通)。
    fn peek_cache(reach: &[(&str, u16, bool)]) -> Arc<Mutex<HubPeek>> {
        let mut cache = HubPeek::default();
        for (host, port, reachable) in reach {
            cache.reach.insert(endpoint(host, *port), *reachable);
        }
        Arc::new(Mutex::new(cache))
    }

    /// 链首进「当前」、fallback 进「已配置」；不回显口令，也不写「可用」。
    #[test]
    fn report_splits_current_and_configured() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![
            candidate("mac", 8787, "secret-main"),
            candidate("10.0.0.9", 8788, ""),
        ];
        ui.hub_history = vec![candidate("wt.picoo.studio", 8787, "remote-secret")];
        ui.hub_connected_index = Some(0);
        ui.hub_peek = peek_cache(&[
            ("mac", 8787, true),
            ("10.0.0.9", 8788, false),
            ("wt.picoo.studio", 8787, true),
        ]);
        let text = report(&ui);
        assert!(
            text.contains("### 当前 Hub\n- 已连接：`mac:8787`（口令有·在线）"),
            "{text}"
        );
        assert!(text.contains("### 已配置 fallback（1 跳）"), "{text}");
        assert!(
            text.contains("- 候选 1：`10.0.0.9:8788`（口令无·离线）"),
            "{text}"
        );
        assert!(text.contains("### 可切换服务器（3 个）"), "{text}");
        assert!(
            text.contains("- 1｜`mac:8787`（口令有·在线） · 当前"),
            "{text}"
        );
        assert!(
            text.contains("- 2｜`10.0.0.9:8788`（口令无·离线） · fallback"),
            "{text}"
        );
        assert!(
            text.contains("- 3｜`wt.picoo.studio:8787`（口令有·在线） · 最近连过"),
            "{text}"
        );
        assert!(!text.contains("secret"), "不该回显口令：{text}");
        assert!(!text.contains("可用"), "端口通也不写「可用」：{text}");

        ui.hub_connected_index = Some(1);
        let text = report(&ui);
        assert!(
            text.contains(
                "### 当前 Hub\n- 已连接：`10.0.0.9:8788`（口令无·离线）\n- 候选链首：`mac:8787`"
            ),
            "{text}"
        );
    }

    /// 端口通但链上没该跳口令只报「口令未验」，不报在线。
    #[test]
    fn report_marks_token_unverified_on_chain() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("127.0.0.1", 8787, "")];
        ui.hub_peek = peek_cache(&[("127.0.0.1", 8787, true)]);
        let text = report(&ui);
        assert!(
            text.contains("`127.0.0.1:8787`（口令无·口令未验）"),
            "{text}"
        );
    }

    /// 探测超时记离线：TEST-NET-1 不可路由，connect_timeout 走满也连不上。
    #[test]
    fn probe_timeout_marks_offline() {
        assert!(
            !probe_port("192.0.2.1", DEFAULT_HUB_PORT, Duration::from_millis(300)),
            "不可路由地址不该算端口通"
        );
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("192.0.2.1", DEFAULT_HUB_PORT, "t")];
        ui.hub_peek = peek_cache(&[("192.0.2.1", DEFAULT_HUB_PORT, false)]);
        let text = report(&ui);
        assert!(text.contains("`192.0.2.1:8787`（口令有·离线）"), "{text}");
    }

    /// 主循环口子只读缓存：3 跳的渲染不透支 50ms 预算。
    #[test]
    fn report_stays_within_main_loop_budget() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![
            candidate("10.0.0.1", 8787, "t"),
            candidate("10.0.0.2", 8787, "t"),
            candidate("10.0.0.3", 8788, ""),
        ];
        ui.hub_peek = peek_cache(&[("10.0.0.1", 8787, true)]);
        let started = std::time::Instant::now();
        let text = report(&ui);
        let spent = started.elapsed();
        assert!(!text.is_empty());
        assert!(
            spent < Duration::from_millis(50),
            "主循环里只读缓存，渲染耗时 {spent:?} 超 50ms"
        );
    }

    /// 探测目标：候选链每跳，按地址去重。
    #[test]
    fn peek_targets_covers_chain_once() {
        let chain = vec![
            candidate("mac", 8787, "t"),
            candidate("10.0.0.9", 9000, "t"),
            candidate("10.0.0.9", 9000, "t"),
        ];
        assert_eq!(
            peek_targets(&chain),
            vec![("mac".to_string(), 8787), ("10.0.0.9".to_string(), 9000)]
        );
    }

    /// 没有 fallback 也说得清；显式 --host 时点名不读写 prefer-hub.json。
    #[test]
    fn report_states_single_chain_and_explicit_host() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "")];
        ui.hub_explicit = true;
        let text = report(&ui);
        assert!(text.contains("没有 fallback"), "{text}");
        assert!(text.contains("显式 `--host`"), "{text}");
        assert!(text.contains("尚有探测结果未返回"), "{text}");
    }

    /// 用法：host、host:port、[v6]:port 三种写法；别的就地报错。
    #[test]
    fn parse_target_accepts_host_and_port_forms() {
        assert_eq!(
            parse_target("10.1.2.3").expect("host"),
            ("10.1.2.3".to_string(), None)
        );
        assert_eq!(
            parse_target(" studio.local:9000 ").expect("host:port"),
            ("studio.local".to_string(), Some(9000))
        );
        assert_eq!(
            parse_target("[::1]:8788").expect("v6"),
            ("::1".to_string(), Some(8788))
        );
        assert_eq!(
            parse_target("::1").expect("裸 v6"),
            ("::1".to_string(), None)
        );
    }

    /// 非法用法：空、多参、带协议与路径、端口不对、端口为 0。
    #[test]
    fn parse_target_rejects_bad_usage() {
        for bad in [
            "", "  ", "a b", "http://a", "a/b", "a:abc", "a:0", "a:70000", "[::1", ":8787",
        ] {
            assert!(parse_target(bad).is_err(), "{bad} 应该报用法");
        }
    }

    /// 链上已有的地址原样复用（口令跟着那一条走，不串到主 hub 的口令）。
    #[test]
    fn candidate_for_reuses_known_candidate() {
        let dir = temp_dir("known");
        let chain = vec![
            candidate("10.0.0.1", 8787, "main"),
            candidate("127.0.0.1", 8787, "local"),
        ];
        let target = candidate_for(&dir, &chain, &[], "127.0.0.1", None);
        assert_eq!(target, candidate("127.0.0.1", 8787, "local"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新地址：本机候选按 hub.token 取口令；非本机沿用当前口令；端口缺省 8787。
    #[test]
    fn candidate_for_resolves_token_and_port() {
        let dir = temp_dir("new");
        std::fs::write(dir.join("hub.token"), "local-secret\n").expect("写 hub.token");
        let chain = vec![candidate("10.0.0.1", 8787, "main")];
        let local = candidate_for(&dir, &chain, &[], "127.0.0.1", None);
        assert_eq!(local.port, DEFAULT_HUB_PORT, "端口缺省 8787");
        assert_eq!(local.token, "local-secret", "本机候选换 hub.token");
        let remote = candidate_for(&dir, &chain, &[], "10.0.0.5", Some(9000));
        assert_eq!(remote, candidate("10.0.0.5", 9000, "main"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 切换成功后写回 prefer-hub.json；显式 --host 与合并文件优先两档都不写，并在文案里点名改哪一处。
    #[test]
    fn after_switch_writes_or_names_the_place_to_edit() {
        let dir = temp_dir("after");
        let chain = vec![candidate("10.0.0.2", 9000, "t")];
        let written = after_switch(&dir, &chain, false);
        assert!(written.contains("已写回 prefer-hub.json"), "{written}");
        let hub = crate::client::device::load_preferred_hub(&dir).expect("回读");
        assert_eq!(hub.host.as_deref(), Some("10.0.0.2"));

        let explicit = after_switch(&dir, &chain, true);
        assert!(explicit.contains("不写 prefer-hub.json"), "{explicit}");

        std::fs::write(
            dir.join(crate::config::CONFIG_FILE),
            r#"{"prefer_hub":{"host":"10.0.0.1"}}"#,
        )
        .expect("写合并配置");
        let merged = after_switch(&dir, &chain, false);
        assert!(
            merged.contains(crate::config::CONFIG_FILE) && merged.contains("prefer_hub"),
            "要指名改哪一处：{merged}"
        );
        assert!(merged.contains("未写"), "{merged}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 清缓存：气泡与任务页都是旧 hub 的，切完不留。
    #[test]
    fn clear_cache_drops_old_hub_state() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "")];
        say(&mut ui, "旧 hub 的回执".into());
        ui.peers = vec!["alice".into()];
        ui.conn_error = Some("连不上".into());
        assert!(!ui.bubbles.is_empty());
        clear_cache(&mut ui);
        assert!(ui.bubbles.is_empty(), "气泡已清");
        assert!(ui.peers.is_empty(), "在线名单已清");
        assert!(ui.task_records.is_empty(), "任务快照已清");
        assert!(ui.conn_error.is_none(), "旧错误已清");
        assert!(ui.hub_chain.len() == 1, "候选链不归清缓存管");
    }

    /// `/hub` 无参只回执：本次不阻塞等探测（预设 running 占位，测试里不起真线程）。
    #[test]
    fn command_without_arg_only_reports() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "secret")];
        ui.hub_peek = Arc::new(Mutex::new(HubPeek {
            running: true,
            ..Default::default()
        }));
        command(&mut ui, "   ");
        assert!(ui.hub_switch.is_none());
        assert_eq!(ui.bubbles.len(), 1, "回执落一条系统气泡");
        assert!(ui.bubbles[0].text.contains("10.0.0.1:8787"));
        assert!(ui.bubbles[0].text.contains("后台探测进行中"));
        assert!(!ui.toast.contains("secret"));
    }

    /// 历史里有、候选链没有的服务器按编号就能切，不再重输地址；口令沿用当时记下的那份。
    #[test]
    fn command_switches_by_number_to_recorded_server() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("127.0.0.1", 8787, "local")];
        ui.hub_history = vec![
            candidate("127.0.0.1", 8787, "local"),
            candidate("wt.picoo.studio", 8787, "remote"),
        ];
        ui.hub_connected_index = Some(0);
        command(&mut ui, " 2 ");
        assert_eq!(
            ui.hub_switch,
            Some(candidate("wt.picoo.studio", 8787, "remote"))
        );
        assert!(ui.toast.contains("正在切到 wt.picoo.studio:8787"), "{}", ui.toast);
    }

    /// 当前已连着列表里的那台时只回执，不重复登记切换；越界序号只报范围。
    #[test]
    fn command_number_handles_current_and_out_of_range() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("127.0.0.1", 8787, "local")];
        ui.hub_history = vec![candidate("wt.picoo.studio", 8787, "remote")];
        ui.hub_connected_index = Some(0);
        command(&mut ui, "1");
        assert!(ui.hub_switch.is_none(), "当前服务器不重复切");
        assert!(ui.toast.contains("已经连着 127.0.0.1:8787"), "{}", ui.toast);
        for bad in ["0", "3", "999"] {
            command(&mut ui, bad);
            assert!(ui.hub_switch.is_none(), "{bad} 不该登记切换");
            assert!(ui.toast.contains("超出范围"), "{bad}: {}", ui.toast);
        }
    }

    /// 手工重输一个曾连过的地址：端口与口令都沿用历史记录。
    #[test]
    fn candidate_for_reuses_recorded_host_and_token() {
        let dir = temp_dir("history");
        let chain = vec![candidate("10.0.0.1", 8787, "main")];
        let history = vec![
            candidate("127.0.0.1", 8787, "local"),
            candidate("wt.picoo.studio", 9000, "remote"),
        ];
        let recorded = candidate_for(&dir, &chain, &history, "wt.picoo.studio", None);
        assert_eq!(recorded, candidate("wt.picoo.studio", 9000, "remote"));
        let explicit = candidate_for(&dir, &chain, &history, "WT.PICOO.STUDIO", Some(9000));
        assert_eq!(explicit, candidate("wt.picoo.studio", 9000, "remote"));
        let unknown = candidate_for(&dir, &chain, &history, "new.example", None);
        assert_eq!(unknown, candidate("new.example", 8787, "main"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 连上后写入本机历史并刷新列表：旧 hub 仍留在后面，之后 `/hub 2` 能切回去。
    #[test]
    fn remember_connected_updates_switching_list() {
        let dir = temp_dir("remember");
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("127.0.0.1", 8787, "local")];
        ui.hub_connected_index = Some(0);
        remember_connected(&mut ui, &dir);
        assert_eq!(
            ui.hub_history,
            vec![candidate("127.0.0.1", 8787, "local")]
        );
        ui.hub_chain = vec![candidate("wt.picoo.studio", 8787, "remote")];
        ui.hub_connected_index = Some(0);
        remember_connected(&mut ui, &dir);
        assert_eq!(
            ui.hub_history,
            vec![
                candidate("wt.picoo.studio", 8787, "remote"),
                candidate("127.0.0.1", 8787, "local")
            ]
        );
        assert_eq!(
            available_servers(&ui)
                .iter()
                .map(HubCandidate::label)
                .collect::<Vec<_>>(),
            vec!["wt.picoo.studio:8787", "127.0.0.1:8787"]
        );
        assert_eq!(
            crate::client::device::load_hub_history(&dir),
            ui.hub_history,
            "历史落盘后下次启动还能列出"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 非法用法只改 toast，不登记切换。
    #[test]
    fn command_rejects_bad_usage() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "t")];
        command(&mut ui, "10.0.0.2:abc");
        assert!(ui.hub_switch.is_none());
        assert!(ui.toast.contains("端口不对"), "{}", ui.toast);
    }
}
