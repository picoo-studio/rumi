pub(crate) mod note {
    pub(crate) const DESCRIPTION: &str = "管理持久笔记。`Rule-`＝Rules 硬规矩，全文注入；`R-`＝Resources 参考资料，不注入；`P-`＝Projects；`A-`＝Areas，注入 summary 作索引（索引不是口径，动手前读全文）；`Archive-`＝Archives，不注入。新建或改名前先 list 对齐既有族；分类按「我现在和它的关系」不按学科主题；命名 `<前缀>-<域>-<主题>`，同族合并，新增域先问用户。其余笔记自由正文，自动沉淀与召回。单篇 32KB 硬拒。项目口径卡走 decision_list/decision_show/decision_propose；草案须用户显式 /口径 确认才生效。支持 search 按关键词检索未归档笔记。";
    pub(crate) const ACTION: &str = "操作类型";
    pub(crate) const NAME: &str = "笔记名";
    pub(crate) const QUERY: &str = "search 必填：查旧口径、相关规则或主题的关键词；命中后用 get 读原文";
    pub(crate) const LIMIT: &str = "仅 search；返回最多几条，默认 5，范围 1–10";
    pub(crate) const NEW_NAME: &str = "重命名后的笔记名";
    pub(crate) const SOURCES: &str = "合并的源笔记";
    pub(crate) const TARGET: &str = "合并后的笔记名";
    pub(crate) const CONTENT: &str = "笔记全文";
    pub(crate) const OLD_TEXT: &str = "要替换的原文";
    pub(crate) const EXPECTED_SHA256: &str = "edit 必填：先 get，原样传入该次回执的 sha256";
    pub(crate) const NEW_TEXT: &str = "替换后的文本";
    pub(crate) const DECISION_ID: &str = "口径卡 ID（dc-…）；decision_show 必填";
    pub(crate) const DECISION_SCOPE: &str = "口径作用域/项目，如 餐饮自助餐；global 对所有任务生效";
    pub(crate) const DECISION_KIND: &str = "口径卡类型：goal 目标、rule 规则、metric 指标定义";
    pub(crate) const DECISION_TITLE: &str = "口径卡短标题/指标名";
    pub(crate) const DECISION_STATEMENT: &str = "口径内容、定义、公式、分母及纳入排除规则";
    pub(crate) const DECISION_EVIDENCE: &str = "依据：用户原话、来源消息或可核对链接；草案需要";
    pub(crate) const DECISION_SUPERSEDES: &str = "可选：要替代的当前生效口径卡 ID；确认本草案时旧卡才会失效";
}

pub(crate) mod cron {
    pub(crate) const DESCRIPTION: &str = "定时任务，对话建/停：list/show/create/update/run/dry/pause/resume/delete；到点后台跑完，有结果才汇报。仅发起人或主人可改删；machine 缺省本机；dry 只分析。";
    pub(crate) const ACTION: &str = "操作类型";
    pub(crate) const ID: &str = "定时任务 ID；除 list/create 外必填";
    pub(crate) const FROM: &str = "代操作人姓名；通常省略，默认本机身份";
    pub(crate) const DEF: &str = "create 的完整定义（name/schedule/card 等）；machine 可省略，缺省本机，跨机才填机器名。time_budget_minutes 为单轮时间预算（分钟，0=按节拍自取 70%），超时强制收尾并记超时与已到进度。card.decision_scope 可绑定当前生效口径（global 自动带出），decision_pins 由 Hub 刷新无需手填。创建先做静态可运行性校验（字段/步骤/机器/执行器登记与后端配置），不通过即创建失败、不落盘，校验不派发执行";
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
        text.push_str("等外部结果（构建、别的设备、远端会话）不要 sleep 反复短轮询：一次等到位，或结束本回合稍后再查；超时后同一命令不要立刻重试。");
        text
    }
}
