pub(crate) mod note {
    pub(crate) const DESCRIPTION: &str = "管理持久笔记。`Rule-`＝Rules 硬规矩，全文注入；`R-`＝Resources 参考资料，不注入；`P-`＝Projects；`A-`＝Areas，注入 summary 作索引（索引不是口径，动手前读全文）；`Archive-`＝Archives，不注入。新建或改名前先 list 对齐既有族；分类按「我现在和它的关系」不按学科主题；命名 `<前缀>-<域>-<主题>`，同族合并，新增域先问用户。其余笔记自由正文，自动沉淀与召回。单篇 32KB 硬拒。";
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

pub(crate) mod cron {
    pub(crate) const DESCRIPTION: &str = "定时任务，对话建/停：list/show/create/update/run/dry/pause/resume/delete；到点后台跑完，有结果才汇报。仅发起人或主人可改删；machine 缺省本机；dry 只分析。";
    pub(crate) const ACTION: &str = "操作类型";
    pub(crate) const ID: &str = "定时任务 ID；除 list/create 外必填";
    pub(crate) const FROM: &str = "代操作人姓名；通常省略，默认本机身份";
    pub(crate) const DEF: &str = "create 的完整定义（name/schedule/card 等）；machine 可省略，缺省本机，跨机才填机器名。time_budget_minutes 为单轮时间预算（分钟，0=按节拍自取 70%），超时强制收尾并记超时与已到进度。创建先做静态可运行性校验（字段/步骤/机器/执行器登记与后端配置），不通过即创建失败、不落盘，校验不派发执行";
    pub(crate) const PATCH: &str = "update 的改动；card 字段可写顶层或 card 下";
}

pub(crate) mod skill {
    pub(crate) const DESCRIPTION: &str = "读本机技能手册：不带 skill 列清单；给 skill 出正文与分册清单；再加 path 读该技能目录内的分册。命中清单里的技能先读正文再动手。";
    pub(crate) const SKILL: &str = "技能名；省略则列出全部已发现技能";
    pub(crate) const PATH: &str =
        "技能目录内的相对路径（如 references/routing.md）；省略读 SKILL.md 正文";
}

pub(crate) mod dsbot {
    pub(crate) const DESCRIPTION: &str = "给 DS-Bot 发消息，分通知与任务：notice 写 Bot 长期记忆（静默，不唤醒），task 走 chat 唤醒 Bot 跑一轮，bots 列 Bot，run 查任务结果。正文自动带 [通知]/[任务] 信封，不要自己加。";
    pub(crate) const ACTION: &str = "bots 列 Bot；notice 通知（写记忆）；task 任务（唤醒 Bot）；run 查任务结果";
    pub(crate) const BOT: &str = "task／notice 必填：Bot 的 id 或名字（先 bots 查）；缺省取配置的默认 Bot";
    pub(crate) const TEXT: &str = "notice／task 必填：要发出去的正文";
    pub(crate) const TITLE: &str = "task 可选：这轮任务的短标题";
    pub(crate) const WAIT_SECS: &str = "task 可选：等结果秒数，0（默认）立即回 run，上限 60";
    pub(crate) const RUN_ID: &str = "run 必填：task 回执里的 run_id";
}

pub(crate) mod reach {
    pub(crate) const DESCRIPTION: &str = "reach：list 列可达目标，probe 探活，assign 派任务，ssh 在目标上跑命令。target 取 list 回执里 agents 的 target；ssh 默认 60s 超时。";
    pub(crate) const ACTION: &str = "list 名册；probe 探活；assign 派单；ssh 远端命令";
    pub(crate) const TARGET: &str = "除 list 外必填：list 回执里 agents 项的 target";
    pub(crate) const TEXT: &str = "assign 必填：要这个目标做什么";
    pub(crate) const COMMAND: &str = "ssh 必填：在目标上执行的命令";
    pub(crate) const TIMEOUT_SECS: &str = "ssh 超时秒数，默认 60，上限 600";
    pub(crate) const ACCEPTANCE: &str = "可选：核对参考，并入目标正文供交付对照（不再是建卡门禁）";
    pub(crate) const DISPATCH: &str =
        "assign 可选：input{reference,version} 与 output{reference,subject}，同 rumi_task create";
}

pub(crate) mod workspace {
    use std::path::PathBuf;

    pub(crate) const NOTES_PATH_HINT: &str = "~/.rumi/notes 下路径请改用 rumi_note get/write。";
    pub(crate) const READ_URL_HINT: &str = "；path 也可输 file:// 或 http(s):// URL：图片直接看图，文本按行读（offset/limit 照用）。";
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
        text.push_str("等外部结果（构建、别的设备、远端会话）不要 sleep 反复短轮询：一次等到位，或结束本回合稍后再查；超时后同一命令不要立刻重试。");
        text
    }
}
