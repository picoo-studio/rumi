//! `/hub`：列候选、切 hub、切完写回 prefer-hub.json。
//!
//! 切换只换地址与口令：目标链仍交给 `spawn_boot`，逐跳与终止语义不改。
//! 切换失败留在原 hub 并说清原因，不静默降级到链上的下一跳。

use super::*;
use crate::client::device::{HubCandidate, DEFAULT_HUB_PORT};

const USAGE: &str = "用法 /hub（列候选）或 /hub <host[:port]>（切过去）";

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

/// `/hub` 无参：当前连接在链首，其后是 prefer-hub.json 的 fallback；口令只说有无。
pub(super) fn report(ui: &UiState) -> String {
    let Some(current) = ui.hub_chain.first() else {
        return "还没连上 hub，读不到候选".into();
    };
    let mut lines = vec![format!(
        "当前 hub {}（口令{}）· 候选链 {} 跳，/hub <host[:port]> 切过去",
        current.label(),
        has_token(&current.token),
        ui.hub_chain.len()
    )];
    for (index, candidate) in ui.hub_chain.iter().enumerate().skip(1) {
        lines.push(format!(
            "· 候选 {index} {}（口令{}）",
            candidate.label(),
            has_token(&candidate.token)
        ));
    }
    if ui.hub_chain.len() == 1 {
        lines.push("· 没有 fallback：prefer-hub.json 里没有配置别的地址".into());
    }
    if ui.hub_explicit {
        lines.push("· 显式 --host 启动：不读写 prefer-hub.json".into());
    }
    lines.join("\n")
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
    if arg.trim().is_empty() {
        let text = report(ui);
        ui.toast = match ui.hub_chain.first() {
            Some(current) => format!(
                "当前 {}，候选 {} 个（明细见上）",
                current.label(),
                ui.hub_chain.len()
            ),
            None => text.clone(),
        };
        say(ui, text);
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
    let (host, port) = match parse_target(arg) {
        Ok(target) => target,
        Err(why) => {
            ui.toast = why;
            return;
        }
    };
    let Some(data) = crate::data_dir() else {
        ui.toast = "不知道 rumi 数据目录，切不了 hub".into();
        return;
    };
    let target = candidate_for(data, &ui.hub_chain, &host, port);
    if ui.hub_chain.first() == Some(&target) {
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

/// 目标地址的完整候选：端口缺省沿用链上同主机的写法，口令沿用 prefer-hub.json／hub.token 的现有口径。
/// 都对不上就用当前口令——切本机 hub 时 ensure_hub 仍按本机口令鉴权。
pub(super) fn candidate_for(
    data: &std::path::Path,
    chain: &[HubCandidate],
    host: &str,
    port: Option<u16>,
) -> HubCandidate {
    let port = port
        .or_else(|| {
            chain
                .iter()
                .find(|known| known.host == host)
                .map(|known| known.port)
        })
        .unwrap_or(DEFAULT_HUB_PORT);
    if let Some(known) = chain
        .iter()
        .find(|known| known.host == host && known.port == port)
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
    if crate::config::section(data, "prefer_hub", "prefer-hub.json").is_some() {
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
    ui.bubbles.clear();
    ui.peers.clear();
    ui.devices.clear();
    ui.agents.clear();
    ui.backends.clear();
    ui.unread.clear();
    ui.pending_send.clear();
    ui.task_pool = None;
    ui.conn_error = None;
    ui.notice_open.clear();
    ui.notice_focus = None;
    ui.selection_anchor = None;
    ui.selection_end = None;
    ui.progress = Default::default();
    ui.transcript_cache = Default::default();
    // 任务页／cron 页／笔记页的列表、选中项与详情缓存都是新 hub 的。
    ui.tasks = Default::default();
    ui.scroll = 0;
    ui.follow = true;
}

fn say(ui: &mut UiState, text: String) {
    ui.bubbles.push(Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text,
        status: String::new(),
        phase: Phase::Done,
        ts: rumi_core::protocol::now_ms(),
        tag: String::new(),
        task_id: String::new(),
    });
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

    /// 无参回执：地址逐条列出，口令只说有无，明文一个字符都不出现。
    #[test]
    fn report_lists_chain_without_token_text() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![
            candidate("10.0.0.1", 8787, "secret-main"),
            candidate("127.0.0.1", 8787, ""),
            candidate("10.0.0.9", 8788, "secret-fallback"),
        ];
        let text = report(&ui);
        for expect in ["10.0.0.1:8787", "127.0.0.1:8787", "10.0.0.9:8788"] {
            assert!(text.contains(expect), "缺 {expect}：{text}");
        }
        assert!(!text.contains("secret"), "不该回显口令：{text}");
        assert!(text.contains("口令有"), "{text}");
        assert!(text.contains("口令无"), "{text}");
        assert_eq!(text.lines().count(), 3, "一行当前、两行候选：{text}");
    }

    /// 没有 fallback 也说得清；显式 --host 时点名不读写 prefer-hub.json。
    #[test]
    fn report_states_single_chain_and_explicit_host() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "")];
        ui.hub_explicit = true;
        let text = report(&ui);
        assert!(text.contains("没有 fallback"), "{text}");
        assert!(text.contains("显式 --host"), "{text}");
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
        let target = candidate_for(&dir, &chain, "127.0.0.1", None);
        assert_eq!(target, candidate("127.0.0.1", 8787, "local"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 新地址：本机候选按 hub.token 取口令；非本机沿用当前口令；端口缺省 8787。
    #[test]
    fn candidate_for_resolves_token_and_port() {
        let dir = temp_dir("new");
        std::fs::write(dir.join("hub.token"), "local-secret\n").expect("写 hub.token");
        let chain = vec![candidate("10.0.0.1", 8787, "main")];
        let local = candidate_for(&dir, &chain, "127.0.0.1", None);
        assert_eq!(local.port, DEFAULT_HUB_PORT, "端口缺省 8787");
        assert_eq!(local.token, "local-secret", "本机候选换 hub.token");
        let remote = candidate_for(&dir, &chain, "10.0.0.5", Some(9000));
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
        assert!(ui.tasks.records().is_empty(), "任务页已清");
        assert!(ui.conn_error.is_none(), "旧错误已清");
        assert!(ui.hub_chain.len() == 1, "候选链不归清缓存管");
    }

    /// `/hub` 无参不登记切换，只回执。
    #[test]
    fn command_without_arg_only_reports() {
        let mut ui = super::state::bare("tester");
        ui.hub_chain = vec![candidate("10.0.0.1", 8787, "secret")];
        command(&mut ui, "   ");
        assert!(ui.hub_switch.is_none());
        assert_eq!(ui.bubbles.len(), 1, "回执落一条系统气泡");
        assert!(ui.bubbles[0].text.contains("10.0.0.1:8787"));
        assert!(!ui.toast.contains("secret"));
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
