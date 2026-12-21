//! state responsibility extracted from the event loop.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Human,
    Llm,
    Sys,
}

#[derive(Clone)]
pub(super) struct Bubble {
    pub(super) job_id: Option<String>,
    pub(super) scope: Scope,
    pub(super) peer: Option<String>,
    pub(super) kind: Kind,
    pub(super) from: String,
    pub(super) text: String,
    pub(super) details: Option<rumi_core::protocol::TurnDetails>,
    pub(super) status: String,
    pub(super) phase: Phase,
    pub(super) ts: u64,
    /// 机器可识别标记：空＝人类/旧记录，`executor`＝执行器通知，`dispatch`＝任务派发与建卡回报。
    pub(super) tag: String,
    /// 有任务卡时的卡号；折叠行的卡号从这里来。
    pub(super) task_id: String,
}

pub(super) struct PendingSend {
    pub(super) id: String,
    pub(super) text: String,
    pub(super) message: ClientMsg,
    pub(super) owner: String,
    pub(super) queued_at: Instant,
    /// 拼装时的来源清单：重发前据此校验消息体仍出自本次意图。
    pub(super) segments: Vec<super::outbound::Segment>,
    /// 提及改写的原文切片边界（仅聊天帧）：重发时核对正文出自留存原文。
    pub(super) mention: Option<(usize, usize)>,
}

pub(super) struct Inflight {
    pub(super) cancel: watch::Sender<bool>,
    pub(super) job: JobReq,
    pub(super) gen: u64,
    /// 前一段运行日志。不进房间。第二段从这里汇总。
    pub(super) log: Arc<Mutex<RunLog>>,
}

pub(super) enum Note {
    Key(Event),
    /// 键盘增强探测结果（None＝终端不支持，不启用）。
    Keyboard(Option<KeyboardEnhancementFlags>),
    TermOpen(crate::client::term_uri::Request),
    Clipboard(Result<super::clipboard::Content, String>),
    Boot(Result<(super::reconnect::Conn, usize), String>),
    Srv(ServerMsg),
    Down(String),
    JobIdle(u64),
    SideIdle(u64),
    VoiceIdle(String, u64),
    Update(Result<String, String>),
}

pub(super) struct UiState {
    pub(super) name: String,
    /// One window identity, retained across automatic and manual reconnects.
    pub(super) session: String,
    pub(super) peers: Vec<String>,
    /// Live clients behind `peers`. Empty when the hub is old and sent none.
    pub(super) devices: Vec<Device>,
    pub(super) agents: Vec<String>,
    pub(super) backends: Vec<Backend>,
    pub(super) bubbles: Vec<Bubble>,
    pub(super) task_pool: Option<rumi_core::protocol::TaskPool>,
    pub(super) packed_tasks: bool,
    pub(super) input: String,
    pub(super) images: Vec<Image>,
    /// 粘贴截图的临时文件目录（默认 `~/.rumi/cache/clipboard`）：
    /// 输入框里的截图占位就是这里的图片路径，发送时按它读回图。
    pub(super) clipboard_dir: std::path::PathBuf,
    pub(super) cursor: usize,
    pub(super) scroll: usize,
    pub(super) follow: bool,
    pub(super) toast: String,
    /// 连不上 hub 的常驻原因；成功登录后清空。面板空着时要能说出为什么，
    /// 不能只靠一句几秒后消失的 toast。
    pub(super) conn_error: Option<String>,
    /// 等待 Hub 回音的原帧；同一 Hub 重连时沿用原 ID。
    pub(super) pending_send: VecDeque<PendingSend>,
    pub(super) chat_epoch: String,
    pub(super) accept_dm: bool,
    pub(super) queued: usize,
    /// 交互 lane 正在排队的条目（逐条列出，不再只给计数）。
    pub(super) queued_items: Vec<String>,
    pub(super) login: String,
    pub(super) host_name: String,
    /// 本机执行位配置快照：开机读一次，之后只查内存；配置坏了 background 返回 0。
    pub(super) limits: crate::limits::LocalLimits,
    pub(super) busy: bool,
    pub(super) want_join: Option<String>,
    /// TUI 内首启模型后端向导；None＝无需配置。
    pub(super) setup: Option<crate::onboarding::SetupWizard>,
    /// TUI 内初始化完成后需要自动重载。
    pub(super) auto_reload: bool,
    pub(super) view_h: u16,
    pub(super) comp_i: usize,
    pub(super) comp_key: String,
    pub(super) stop_queued: bool,
    pub(super) stop_side: bool,
    /// 空闲时 Ctrl-C 的待确认退出截止时刻。只在「没有可停目标」时置位；
    /// 有东西可停时 Ctrl-C 仍是停止，不是退出。
    pub(super) exit_confirm: Option<Instant>,
    pub(super) want_restart: bool,
    pub(super) want_reload: bool,
    pub(super) want_update: bool,
    pub(super) want_reconnect: bool,
    /// 当前 hub 候选链：链首是首选地址，其后是 fallback。
    /// 启动时由 `hub_candidates` 算，`/hub` 切换后按新目标重算。
    pub(super) hub_chain: Vec<crate::client::device::HubCandidate>,
    /// 当前连接在候选链中的位置；断开时为空。
    pub(super) hub_connected_index: Option<usize>,
    /// 启动时显式给了 `--host`：不读写 prefer-hub.json（沿用命令行语义）。
    pub(super) hub_explicit: bool,
    /// `/hub <host[:port]>` 登记的目标；主循环真去连，连上之前不动旧连接。
    pub(super) hub_switch: Option<crate::client::device::HubCandidate>,
    /// `/hub` 的懒探测缓存（tailscale 快照 + 每跳端口状态）：后台线程写，下一次 `/hub` 读。
    pub(super) hub_peek: std::sync::Arc<std::sync::Mutex<super::hub::HubPeek>>,
    pub(super) palette: Palette,
    pub(super) selectable_lines: Vec<String>,
    pub(super) transcript_origin: (u16, u16),
    /// 本帧输入光标的屏幕位置；画完后把终端光标停在这里，输入法候选框才跟着输入框。
    pub(super) input_cursor: Option<(u16, u16)>,
    pub(super) transcript_size: (u16, u16),
    pub(super) selection_anchor: Option<(u16, u16)>,
    pub(super) selection_end: Option<(u16, u16)>,
    pub(super) ask_marks: Vec<AskHit>,
    pub(super) reply_marks: Vec<ReplyHit>,
    pub(super) name_marks: Vec<NameHit>,
    /// 折叠通知行的可点区域（点一下展开/折回）。
    pub(super) notice_marks: Vec<NoticeHit>,
    pub(super) link_marks: Vec<LinkHit>,
    /// 底栏「在做 N」「异常 M」的可点命中区。
    pub(super) status_marks: Vec<StatusHit>,
    /// 已展开的通知（键见 `transcript::notice_key`）；空 = 全部保持折叠。
    pub(super) notice_open: std::collections::HashSet<u64>,
    /// 刚点过的通知：选中行后按 `t` 跳它的卡。
    pub(super) notice_focus: Option<u64>,
    /// 调试开关（`/tools` 或 `/debug`）：默认关，隐藏对话里的工具详情与中间派单过程。
    pub(super) show_tool_details: bool,
    pub(super) dictionary: super::dictionary::Dictionary,
    /// 开关 `notes.inline_links`：笔记阅读页把反引号里精确命中的笔记名挂成可点链接。
    /// 默认关；关着时渲染与旧版逐字节一致，要退就删这段或置 0。
    pub(super) note_links: bool,
    /// Hub 下发的任务快照：只供对话流的通知折叠与在办状态条读，不再有任务面板。
    pub(super) task_records: Vec<rumi_core::protocol::Task>,
    /// Hub 下发的定时任务列表：右侧详情面板按名字查定义与运行结果。
    pub(super) cron_items: Vec<rumi_core::protocol::CronItem>,
    /// 右侧详情面板：当前对象、滚动位置、已读到的笔记/任务详情。
    pub(super) detail: super::detail::State,
    /// hub 侧笔记清单与正文请求：远端 hub 时本地 notes 目录不作数。
    pub(super) hub_notes: super::notes::HubNotes,
    pub(super) progress: super::progress::State,
    /// 对话页的段落缓存：每段按内容签名记住折行结果，滚动不重算。
    pub(super) transcript_cache: super::transcript::Cache,
}

/// 单测用的空状态：只把判据读到的字段置上值，其余取默认；全程不读盘、不碰 ~/.rumi。
#[cfg(test)]
pub(super) fn bare(name: &str) -> UiState {
    UiState {
        name: name.to_string(),
        session: Default::default(),
        peers: Default::default(),
        devices: Default::default(),
        agents: Default::default(),
        backends: Default::default(),
        bubbles: Default::default(),
        task_pool: Default::default(),
        packed_tasks: Default::default(),
        input: Default::default(),
        // 占位判据按目录匹配：给个永不可能存在的前缀，真实路径不会误命中。
        clipboard_dir: "/rumi-test-clipboard".into(),
        images: Default::default(),
        cursor: Default::default(),
        scroll: Default::default(),
        follow: Default::default(),
        toast: Default::default(),
        conn_error: Default::default(),
        pending_send: Default::default(),
        chat_epoch: String::new(),
        accept_dm: Default::default(),
        queued: Default::default(),
        queued_items: Default::default(),
        login: Default::default(),
        host_name: Default::default(),
        limits: Default::default(),
        busy: Default::default(),
        want_join: Default::default(),
        setup: Default::default(),
        auto_reload: Default::default(),
        view_h: Default::default(),
        comp_i: Default::default(),
        comp_key: Default::default(),
        stop_queued: Default::default(),
        stop_side: Default::default(),
        exit_confirm: Default::default(),
        want_restart: Default::default(),
        want_reload: Default::default(),
        want_update: Default::default(),
        want_reconnect: Default::default(),
        hub_chain: Default::default(),
        hub_connected_index: None,
        hub_explicit: Default::default(),
        hub_switch: Default::default(),
        hub_peek: Default::default(),
        palette: crate::client::theme::load(),
        selectable_lines: Default::default(),
        transcript_origin: Default::default(),
        input_cursor: Default::default(),
        transcript_size: Default::default(),
        selection_anchor: Default::default(),
        selection_end: Default::default(),
        ask_marks: Default::default(),
        reply_marks: Default::default(),
        name_marks: Default::default(),
        notice_marks: Default::default(),
        link_marks: Default::default(),
        status_marks: Default::default(),
        notice_open: Default::default(),
        notice_focus: Default::default(),
        show_tool_details: false,
        dictionary: Default::default(),
        note_links: Default::default(),
        task_records: Default::default(),
        cron_items: Default::default(),
        detail: Default::default(),
        hub_notes: Default::default(),
        progress: Default::default(),
        transcript_cache: Default::default(),
    }
}

pub(super) struct AskHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) text: String,
}

pub(super) struct ReplyHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) text: String,
}

pub(super) struct NameHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) name: String,
}

pub(super) struct NoticeHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    /// 通知的稳定键，对应 `UiState::notice_open`。
    pub(super) key: u64,
}

/// 聊天正文里一个可点词条在屏幕上的位置：任务号、笔记全名、网址。
pub(super) struct LinkHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) link: crate::presentation::links::DictLink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StatusBadgeKind {
    Doing,
    Decision,
    Anomaly,
}

/// 底栏「在做 N」「异常 M」在屏幕上的可点命中区。
pub(super) struct StatusHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) kind: StatusBadgeKind,
}

/// 开关 `notes.inline_links`：任务详情与笔记详情的行内链接，默认开。
/// 置 `RUMI_NOTE_INLINE_LINKS=0`（或 false/off）即退回旧渲染，
/// 关着时正文不挂链接、字典不建篇名索引，与旧版逐字节一致。
pub(super) fn note_inline_links() -> bool {
    !matches!(
        std::env::var("RUMI_NOTE_INLINE_LINKS").as_deref(),
        Ok("0") | Ok("false") | Ok("off")
    )
}
