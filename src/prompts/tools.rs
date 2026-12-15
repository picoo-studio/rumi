pub(crate) mod task_read {
    pub(crate) const DESCRIPTION: &str = "管理任务卡。board 查当前会话可见的账本；tasks 按执行器查在途任务；show 查单卡；create 派单；wait 等待；verify 验收。";
    pub(crate) const QUERY: &str = "仅 board；按卡号、标题或目标中的字面片段查候选，勿传整句问话";
    pub(crate) const STATUSES: &str =
        "仅 board；按账本状态筛选。未指定 query/statuses 时不列已完成和已取消的卡";
    pub(crate) const NEEDS_CONFIRMATION: &str = "仅 board；按是否有未答且未撤回的确认项筛选";
    pub(crate) const CHANNEL: &str =
        "tasks 按执行器名或 owner/device/agent 筛选，省略列全部可见在途任务；不查询操作系统进程";
}

pub(crate) mod note {
    pub(crate) const DESCRIPTION: &str = "管理持久笔记和长期规则；一篇到 5KB 就按概念拆篇（禁开「名-续」），写入过 5KB 回执里告警，32KB 硬拒。名字只从 `R-`/`P-`/`A-`/`Archive-` 起头；`P-`/`A-`/`Archive-` 正文写「管什么／现在到哪／下一步」三行。";
    pub(crate) const ACTION: &str = "操作类型";
    pub(crate) const NAME: &str = "笔记名";
    pub(crate) const NEW_NAME: &str = "重命名后的笔记名";
    pub(crate) const SOURCES: &str = "合并的源笔记";
    pub(crate) const TARGET: &str = "合并后的笔记名";
    pub(crate) const CONTENT: &str = "笔记全文";
    pub(crate) const OLD_TEXT: &str = "要替换的原文";
    pub(crate) const EXPECTED_SHA256: &str = "edit 必填：先 get，原样传入该次回执的 sha256";
    pub(crate) const NEW_TEXT: &str = "替换后的文本";
}

pub(crate) mod task {
    pub(crate) const DESCRIPTION: &str = "建卡、查卡、等结果、验收。wait 超时不判失败、不重派。";
    pub(crate) const DETAIL: &str = "仅 show；省略返回摘要";
    pub(crate) const ACTION: &str =
        "create: text/assignee/dispatch/acceptance; others: task_id";
    pub(crate) const HANDOFF: &str = "只回卡号时 true";
    pub(crate) const AWAIT_RESULT: &str = "create 后等一次；不与 handoff 同用";
    pub(crate) const ASSIGNEE: &str = "接这个任务的执行器 ID，或明确指定的 owner/device/agent 设备目标";
    pub(crate) const DEPENDS_ON: &str = "前置卡号";
    pub(crate) const OUTPUT_REFERENCE: &str =
        "worktree:相对路径；ledger:卡1,卡2 → 逐卡验收 ledger:卡1=状态,卡2=状态，非依赖";
    pub(crate) const ACCEPTANCE: &str = "可核对的通过条件";
    pub(crate) const OFFSET: &str = "show 续页用 next_offset";
    pub(crate) const RECEIPT: &str = "原样复制 show 的 delivery_state.receipt";
    pub(crate) const ACCEPTANCE_RESULT: &str =
        "原样复制验收项 text，evidence 填可回读证据；补验按 verification_return";

}

pub(crate) mod cron {
    pub(crate) const DESCRIPTION: &str = "管理定时任务：list/show 查询，create/update 建改，run/dry 运行试跑，pause/resume/delete 启停删除。仅发起人或工作区主人可改删；改动只影响后续派发。";
    pub(crate) const ACTION: &str = "操作类型";
    pub(crate) const ID: &str = "定时任务 ID；除 list/create 外必填";
    pub(crate) const FROM: &str = "代操作人姓名；通常省略，默认本机身份";
    pub(crate) const DEF: &str = "create 的完整定义（name/schedule/card 等）";
    pub(crate) const PATCH: &str = "update 的改动；card 字段可写顶层或 card 下";
}

pub(crate) mod workspace {
    use std::path::PathBuf;

    pub(crate) const NOTES_PATH_HINT: &str = "~/.rumi/notes 下路径请改用 rumi_note get/write。";
    pub(crate) const OUTSIDE_ROOT_HINT: &str = "其余目录外路径请改用 shell。";
    pub(crate) const SHELL_OBJECT_REQUIRED: &str =
        "shell 参数必须是 JSON 对象，例如 {\"command\":\"git status\"}";
    pub(crate) const SHELL_COMMAND_REQUIRED: &str =
        "shell 需要非空字符串参数 command（整条命令行，按 sh -c 执行），例如 {\"command\":\"git status\"}；可选 cwd、timeout_secs";
    pub(crate) fn scoped_description(base: &str, roots: &[PathBuf]) -> String {
        let root = if roots.is_empty() {
            "当前工作目录".into()
        } else {
            roots
                .iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join("、")
        };
        format!("{base}；仅访问这些根目录内路径：{root}；~/.rumi/notes 下笔记用 rumi_note get/write，不在这几个工具范围内；目录外用 shell；此限制不是安全边界。")
    }

    pub(crate) fn shell(default_secs: u64, max_secs: u64, session: bool) -> String {
        let mut text = format!(
            "在工作区执行 shell 命令：整行命令作为字符串 command 传入（sh -c 执行），可给 cwd 与 timeout_secs；默认超时 {default_secs} 秒，最大 {max_secs} 秒。"
        );
        if session {
            text.push_str("会话 lane 同样受权限 allow 名单与黑名单约束。");
        }
        text
    }
}
