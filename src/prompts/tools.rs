pub(crate) mod bot {
    pub(crate) const DESCRIPTION: &str =
        "管理执行器身份：duty 写职责正文，rules_scope 定 R- 笔记归属。";
    pub(crate) const NAME: &str = "bot 名";
    pub(crate) const RULES_SCOPE: &str =
        "执行器规则范围：注入同 scope 及全局 R- 笔记；空时使用运行配置或执行器名";
    pub(crate) const DUTY: &str = "职责正文全文，落盘 bots/{bot}/duty.md";
    pub(crate) const INCLUDE_ARCHIVED: &str = "是否包含已归档 bot";
    pub(crate) const LIMIT: &str = "返回数量上限";
}

pub(crate) mod executor_read {
    pub(crate) const DESCRIPTION: &str = "只读查证：board 查当前会话可见的任务账本，包含待开始、待确认、阻塞等，不局限于在途执行；tasks 按执行器查在途任务；show 查卡的状态、历史或产物；AIDE 的 list/get/history 查执行会话。不建卡、不触发执行。";
    pub(crate) const QUERY: &str = "仅 board；按卡号、标题或目标中的字面片段查候选，勿传整句问话";
    pub(crate) const STATUSES: &str =
        "仅 board；按账本状态筛选。未指定 query/statuses 时不列已完成和已取消的卡";
    pub(crate) const NEEDS_CONFIRMATION: &str = "仅 board；按是否有未答且未撤回的确认项筛选";
    pub(crate) const CHANNEL: &str = "tasks 按执行器名或 owner/device/agent 筛选，省略列所有执行器。list 默认 aide（查会话），传其他执行器则查在途任务。get/history 仅限 aide";
    pub(crate) const TASK_ID: &str = "show 必填；其余动作可按任务卡限定查询";
    pub(crate) const SESSION_ID: &str = "AIDE get/history 必填；先用 list 查登记的 ID";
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

pub(crate) mod plan {
    pub(crate) const DESCRIPTION: &str = "维护当前会话的目标、范围、步骤、进度和验收项。步骤在这里定；升任务时单向映射成卡上 steps/cursor，卡上不改 steps。";
    pub(crate) const GOAL: &str = "目标，一句话";
    pub(crate) const SCOPE: &str = "修改范围";
    pub(crate) const NO_GO: &str = "禁区";
    pub(crate) const ACCEPTANCE: &str = "待验清单，不含通过或失败结论";
    pub(crate) const ITEMS: &str = "当前步骤";
    pub(crate) const SUMMARY: &str = "这一步的结果，一两句";
    pub(crate) const REDO: &str = "确实要重做已完成的这一步";
}

pub(crate) mod task {
    pub(crate) const DESCRIPTION: &str = "建卡、查卡、等结果、验收。wait 超时不判失败、不重派。";
    pub(crate) const DETAIL: &str = "仅 show；省略返回摘要";
    pub(crate) const ACTION: &str =
        "create: text/assignee_bot/dispatch/acceptance; others: task_id";
    pub(crate) const HANDOFF: &str = "只回卡号时 true";
    pub(crate) const AWAIT_RESULT: &str = "create 后等一次；不与 handoff 同用";
    pub(crate) const ASSIGNEE_BOT: &str =
        "Copilot: copilot；新 AIDE: aide + dispatch.executor=aide；旧会话不建卡";
    pub(crate) const DEPENDS_ON: &str = "前置卡号";
    pub(crate) const DISPATCH: &str = "本机产物用 worktree:相对路径";
    pub(crate) const EXECUTOR: &str = "仅明确交 AIDE 时填";
    pub(crate) const ACCEPTANCE: &str = "可核对的通过条件";
    pub(crate) const OFFSET: &str = "show 续页用 next_offset";
    pub(crate) const RECEIPT: &str = "原样复制 show 的 delivery_state.receipt";
    pub(crate) const ACCEPTANCE_RESULT: &str =
        "原样复制验收项 text，evidence 填可回读证据；补验按 verification_return";

    pub(crate) fn missing_executor_prefix(title: &str) -> String {
        format!("建议标题加执行器前缀：[Rumi runner] {title}")
    }

    pub(crate) fn unknown_executor_prefix(name: &str, choices: &[&str]) -> String {
        format!("未知执行器 {name}，可选：{}", choices.join("／"))
    }
}

pub(crate) mod workspace {
    use std::path::PathBuf;

    pub(crate) const NOTES_PATH_HINT: &str = "~/.rumi/notes 下路径请改用 rumi_note get/write。";
    pub(crate) const OUTSIDE_ROOT_HINT: &str = "其余目录外路径请改用 shell。";
    pub(crate) const SHELL_OBJECT_REQUIRED: &str =
        "shell 参数必须是 JSON 对象，例如 {\"command\":\"git status\"}";
    pub(crate) const SHELL_COMMAND_REQUIRED: &str =
        "shell 需要非空字符串参数 command（整条命令行，按 sh -c 执行），例如 {\"command\":\"git status\"}；可选 cwd、timeout_secs";
    pub(crate) const LIST_PATH: &str = "目录；相对于工作区根目录";
    pub(crate) const LIST_HIDDEN: &str = "包含隐藏文件";
    pub(crate) const LIST_GLOB: &str = "文件名通配符";

    pub(crate) fn list(default_depth: usize, max_depth: usize, default_limit: usize) -> String {
        format!("列出工作区文件和目录，目录以 `/` 结尾；默认深度 {default_depth}，最多 {max_depth}；默认最多 {default_limit} 项，到上限即停，跳过 .git、target 等噪声目录。")
    }

    pub(crate) fn list_depth(default: usize) -> String {
        format!("递归深度，默认 {default}")
    }

    pub(crate) fn list_limit(default: usize) -> String {
        format!("返回数量上限，默认 {default}")
    }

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
