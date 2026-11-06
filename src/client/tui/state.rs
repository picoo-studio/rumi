//! state responsibility extracted from the event loop.

use super::*;

pub struct ClientOpts {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub name: Option<String>,
    pub allow_tools: bool,
    pub accept_dm: bool,
    pub edit: bool,
    pub data: std::path::PathBuf,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum View {
    Room,
    #[allow(dead_code)] // 私聊入口已移除，保留视图供兼容逻辑和测试使用。
    Dm(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Human,
    Copilot,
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
    pub(super) status: String,
    pub(super) phase: Phase,
    pub(super) ts: u64,
}

#[derive(Clone, Default)]
pub(super) struct Place {
    pub(super) cwd: String,
    pub(super) context: String,
}

pub(super) struct Inflight {
    pub(super) cancel: watch::Sender<bool>,
    pub(super) job: JobReq,
    pub(super) gen: u64,
    /// 前一段运行日志。不进房间。第二段从这里汇总。
    pub(super) log: Arc<Mutex<RunLog>>,
}

#[derive(Clone)]
pub(super) struct JobReq {
    pub(super) job_id: String,
    pub(super) runner: String,
    pub(super) scope: Scope,
    pub(super) asker: String,
    pub(super) to: Option<String>,
    pub(super) text: String,
    pub(super) images: Vec<Image>,
    pub(super) transcript: Vec<crate::protocol::Line>,
    pub(super) edit: bool,
    pub(super) rumi: bool,
    pub(super) review: bool,
    /// 断线挂起。job_id 已作废，必须重新 Say，等新 Job。不能拿它发 Prog。
    pub(super) reissue: bool,
    /// Non-empty: run on that agent's copilot, not the shared one.
    pub(super) voice: String,
    /// Where the other rumi turn is, if this is the second slot.
    pub(super) prior: String,
    /// Body of `agents/{voice}.md`. Empty when this voice has no paired file.
    pub(super) duty: String,
    pub(super) chat: bool,
    pub(super) task: bool,
    pub(super) foreground: bool,
}

pub(super) enum Note {
    Key(Event),
    TermOpen(crate::client::term_uri::Request),
    Clipboard(Result<clipboard::Content, String>),
    Boot(
        Result<
            (
                tokio::net::tcp::OwnedReadHalf,
                tokio::net::tcp::OwnedWriteHalf,
            ),
            String,
        >,
    ),
    Srv(ServerMsg),
    Down(String),
    JobIdle(u64),
    SideIdle(u64),
    VoiceIdle(String, u64),
    Update(Result<(), String>),
}

pub(super) struct UiState {
    pub(super) name: String,
    pub(super) peers: Vec<String>,
    /// Live clients behind `peers`. Empty when the hub is old and sent none.
    pub(super) devices: Vec<Device>,
    pub(super) agents: Vec<String>,
    pub(super) mounts: Vec<String>,
    pub(super) backends: Vec<Backend>,
    /// Working directory and context path for mounts this client owns.
    pub(super) places: HashMap<String, Place>,
    pub(super) drop_voice: Option<String>,
    /// After `drop_voice`, start this mount again in its saved directory.
    pub(super) rewarm: Option<String>,
    pub(super) view: View,
    pub(super) bubbles: Vec<Bubble>,
    pub(super) task_pool: Option<crate::protocol::TaskPool>,
    pub(super) input: String,
    pub(super) images: Vec<Image>,
    pub(super) cursor: usize,
    pub(super) scroll: usize,
    pub(super) follow: bool,
    pub(super) toast: String,
    /// 已交给本地发送队列、尚等 hub 回音的原文；Err/断线时回填。
    pub(super) pending_send: Option<String>,
    pub(super) accept_dm: bool,
    #[allow(dead_code)] // 只从启动参数写入，任务侧目前固定开工具
    pub(super) allow_tools: bool,
    pub(super) queued: usize,
    pub(super) spin: usize,
    pub(super) unread: HashSet<String>,
    pub(super) login: String,
    pub(super) host_name: String,
    pub(super) linked_device_count: usize,
    pub(super) busy: bool,
    pub(super) want_join: Option<String>,
    pub(super) view_h: u16,
    pub(super) comp_i: usize,
    pub(super) comp_key: String,
    pub(super) stop_queued: bool,
    pub(super) stop_side: bool,
    pub(super) want_restart: bool,
    pub(super) want_reload: bool,
    pub(super) want_update: bool,
    pub(super) want_reconnect: bool,
    pub(super) palette: Palette,
    pub(super) selectable_lines: Vec<String>,
    pub(super) transcript_origin: (u16, u16),
    pub(super) transcript_size: (u16, u16),
    pub(super) selection_anchor: Option<(u16, u16)>,
    pub(super) selection_end: Option<(u16, u16)>,
    pub(super) ask_marks: Vec<AskHit>,
    pub(super) reply_marks: Vec<ReplyHit>,
    pub(super) name_marks: Vec<NameHit>,
    pub(super) active_expanded: bool,
    pub(super) active_toggle: Option<ratatui::layout::Rect>,
    pub(super) tasks: tasks::State,
    pub(super) term_links: super::term_links::State,
    pub(super) progress: super::progress::State,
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

#[cfg(test)]
mod boundary_tests {
    #[test]
    fn event_loop_entry_stays_below_the_parallel_edit_limit() {
        let entry = include_str!("mod.rs");
        assert!(
            entry.lines().count() <= 1200,
            "move new implementation to its responsibility owner, not tui/mod.rs"
        );
    }
}
