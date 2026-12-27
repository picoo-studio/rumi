# 07 · CLI、呈现层与权限安全

本册覆盖命令行入口 `cli`、呈现层 `presentation` 与权限安全 `security` 三块外围支撑。
`src/cli/` 是进程入口与本机运维命令（参数解析、数据目录、hub 拉起/重启、配置查询与首次配置、设备清单、房间长回复分页）；`src/presentation/` 是与 UI 状态无关的回复口径与文本语义（词条、链接、Markdown、表格）；`src/security/` 提供工具权限判定（lane 分档 + 硬拒黑名单）与日志脱敏。三者共同点：都以显式命令与结构化数据为准，权限与配置写坏时一律 fail-closed。
**已移除能力**：配置迁移入口（`rumi config migrate`）、内置通知（`notify.rs`）与事故备份批处理（`backups`）已随 12-24/25 清理移除；旧文件现在只回落读取。

### `src/cli/mod.rs`
- 职责：CLI 总入口。解析 argv 分流到 6 个入口子命令（`update`/`__reload-hub`/`config`/`send`/`result`/`device`）或三种运行形态（TUI 客户端、`serve` 前台 hub、`runner` 无界面执行端）；负责数据目录解析、prefer-hub 偏好回落、口令选择、本机 hub 自动拉起与重启、过期 runner 重启。`rumi service`/`rumi channel`/`rumi worktree`/`rumi executor` 等子命令与 `fix/task/jobs/cron/prefs/agent` 旧命令已移除。
- 关键类型/函数/常量（按功能块）：
  - 入口与分流：`Args`、`EntryCommand`（Update/ReloadHub/Config/Send/Result/Device）、`entry_command`（只认这 6 个名字，其余返回 None）、`run`（`in_task_process` 时先过 `perm::task_cli_denial`；`--version` 短路；TUI 首启经 `cli::config::ensure_base_setup` 补基础配置后重解析参数）、`version_text`。
  - 常量：`DEFAULT_CLIENT_HOST: &str = "127.0.0.1"`、`DEFAULT_HUB_BIND_HOST: &str = "0.0.0.0"`、`HUB_OUTPUT_LOG: &str = "hub.stdout.log"`、`HUB_START_TIMEOUT: Duration = 30s`、`HUB_START_POLL_INTERVAL: Duration = 50ms`、`SIGTERM: i32 = 15`、`SIGKILL: i32 = 9`、`ACTIVE_JOB_WINDOW_MS: u64 = 6*60*60*1000`（1210 小时）、`LOOPBACK_HUB_DETECT_TIMEOUT: Duration = 200ms`、`REMOTE_HUB_DETECT_TIMEOUT: Duration = 3000ms`；默认端口 `port: 8787`、`http_port: 0` 在 `parse_args_from`。
  - 参数与数据目录：`parse_args_from`（serve/runner 互斥、--token-file 仅 serve/runner、--service 仅 runner 且不收临时连接参数）、`client_args_with_preferred_hub`（send/result 注入偏好 host/port/token）、`normalized_token`、`auto_local_loopback_token`（回环且无显式口令时先 `config::hub_token` 再 `{data}/token`）、`read_trimmed_token_file`、`data_dir`（优先级 `--data` > `RUMI_DATA` > `$HOME/.rumi` > `data`）、`print_help`。
  - hub 拉起与元数据：`ensure_hub`（回环才自动拉起，任务进程拒绝）、`auto_spawned_hub_launch`、`wait_for_hub_ready`、`start_and_wait`、`HubMeta`（pid/exe/build/launch）、`HubLaunch`、`hub_meta_path`（`{data}/hub.json`）、`write_hub_meta`（tmp+rename 原子写）、`read_hub_meta`、`publish_hub_meta`、`remove_own_hub_meta`、`build_stamp`（mtime 毫秒+文件大小）、`exe_build`、`hub_is_old`（同 exe 不同 build 才算旧）、`note_stale_hub`与 `HUB_NOTE`/`take_hub_note`（旧 hub 只提示不自动重启）。
  - hub 重启与运行任务判定：`reload_hub_force`→ `reload_hub_ex`（18787 受保护、仅回环、须有官方 launch 配置且端口相符）、`stop_hub`（SIGTERM 等 3s 再 SIGKILL 等 1s）、`wait_port_free`、`signal_pid`（排除 pid≤1 和自己）、`job_is_running`（phase 为 inflight/thinking/streaming/pulse/note 且 6 小时内更新）、`active_running_jobs`（查 ledger）、`wait_serve_stop`（Ctrl-C/SIGTERM，退出前 sleep 400ms 收尾）。
  - runner 重启：`split_command_tokens`、`command_option`、`process_runner_restart_plan`、`wait_runner_lock_free/taken`（`runner.lock` 文件锁，50ms 轮询）、`spawn_runner`（setsid 脱离）、`restart_outdated_runners`（核对 started_at 防 PID 替换，SIGTERM 后等锁 6s、新进程接管锁 2s）、`restart_self`（unix 用 exec）。
  - update：`UpdateArgs`/`parse_update_args`（仅 --restart 与 --help）、`update_entry`（委托 `crate::update::run_with_options`）。
  - 连接探测与 spawn：`is_loopback`（127.0.0.1/localhost/::1）、`can_connect`、`spawn_serve`、`serve_command`（口令写 `{data}/hub.token` 0600，经 `--token-file` 传递不进 argv；stdout/stderr 共用 `log/service/hub.stdout.log`；setsid）。
  - 测试：`parse_update_args_tests`、`hub_start_tests` 与 `cli/config.rs` 的 init/llm 单测。
- 上下游：依赖 `crate::client::tui`/`client::runner`/`client::device`（偏好与进程表）、`crate::hub::start_hub`、`crate::update`、`crate::ledger`、`crate::config`、`crate::security::perm`、`rumi_core::protocol`；被 `src/lib.rs`（run 入口）、`client/tui/mod.rs`（ensure_hub/reload/take_hub_note/active_running_jobs）、`client/send.rs`、`update.rs`（restart_outdated_runners）、`security/perm.rs`（entry_command/data_dir/is_loopback 复用分类）、`repo_policy.rs` 等使用。

### `src/cli/config.rs`
- 职责：`rumi config show|init|llm` 子命令。show 打印三个配置节与三个密钥各自由哪份文件生效；init 首次写默认 `rumi.config.json`（含 session/task 分 lane 权限）与 `rumi.key`（生成 hub_token，0600），已存在的文件不覆盖；llm 显式配置 OpenAI 兼容模型网关（写 `llm.json` + `rumi.key`）。旧配置迁移入口已移除，旧文件只回落读取。
- 关键类型/函数/常量：`USAGE`、`entry`（返回进程退出码 0/1/2）、`init`、`ensure_base_setup`（首次引导补基础配置与密钥）、`llm_entry`/`llm_status`、`is_local_gateway_url`、`default_permissions`/`default_config_doc`、`random_token`、`read_json_*`、`write_private`（临时文件 create_new + rename，private 时 unix mode 0600）。测试覆盖首次写入与不覆盖已有文件、llm 配置。
- 上下游：依赖 `crate::config`（config_path/key_path/describe_sources/KEY_SOURCES）、`crate::cli::data_dir`；被 `cli/mod.rs` 的 `Config` 分流调用与 TUI 首启（`ensure_base_setup`）使用；`security/perm.rs` 硬拒任务进程调用 `rumi config`（--help 除外）。

### `src/cli/device.rs`
- 职责：`rumi device` 子命令：list（查看设备配置与 roles）、status（Hub 汇总源码/release/进程，可加 `--device`）、role set/add/remove（设备通用职能标签）。
- 关键类型/函数/常量：`entry`（手写 argv 解析，只认 `--data`/`--device`/`--role`/`--roles`，其余报用法）；`run_status` 经 `crate::device_rpc::device_status` 取 Hub 汇总结果。
- 上下游：依赖 `crate::client::device`（linked_devices_path/load/save/set_device_roles/normalize）、`crate::device_rpc::device_status`、`crate::cli::data_dir`；被 `cli/mod.rs` 的 `Device` 分流调用。tailscale 同步与隧道子命令已移除。

### `src/cli/room_result.rs`
- 职责：`rumi result <id>`：静默连接 hub，用 `ClientMsg::RoomResult` 按 offset 分页拉取房间长回复全文写到 stdout；防续读位置不前进的死循环。
- 关键类型/函数/常量：`entry`（唯一函数；默认 host 127.0.0.1、port 8787；连接与每页请求均 10s 超时（`Duration::from_secs(10)`）；`next_offset` 未前进报错，`None` 结束）。
- 上下游：依赖 `rumi_core::client::Client`（connect_silent）与 `rumi_core::protocol::{ClientMsg, ServerMsg}`；被 `cli/mod.rs` 的 `Result` 分流调用；host/port/token 由 `client_args_with_preferred_hub` 预先注入偏好。

### `src/presentation/mod.rs`
- 职责：呈现层门面：声明 glossary/links/markdown/reply/table 五个子模块，re-export `final_text`/`split_reasoning`/`trim_owned`/`warn_reply_style`/`REPLY_STYLE`/`TableIntent`；定位是「共享回复呈现：输出约定与文本语义，不含 UI 状态」。
- 关键类型/函数/常量：`pub(crate) use reply::{final_text, split_reasoning, trim_owned, warn_reply_style, REPLY_STYLE}`、`pub(crate) use table::TableIntent`；glossary/links/markdown 为 pub(crate) 模块，reply/table 私有仅经 re-export。
- 上下游：被 `src/agent/`（llm/rig_loop/rig_hook）、`src/prompts/system.rs`、`src/client/tui/` 各视图、`src/cli/mod.rs`（links::install）使用。

### `src/presentation/glossary.rs`
- 职责：词条（字典）语义：从 `R-*.md` 笔记（frontmatter `entry: true`）与 Markdown 表格解析 `DictEntry`；提供大小写不敏感、ASCII 词边界约束的最长匹配索引 `GlossaryIndex`，以及 `【词条】`/`#词条` 标记识别，供 TUI 弹窗与补全使用。
- 关键类型/函数/常量：`ENTRY_PREFIX: &str = "R-"`、`ENTRY_EXT: &str = ".md"`、`DEFINITION_MAX_CHARS: usize = 48`（定义/hint 截断上限，超出末位换省略号）；`DictEntry`（term/definition/source/registered/link）、`entry_from_note`（定义优先 frontmatter `summary:` 第一分句，来源标「规则摘要」）、`summary_definition`（按 `，。` 切首句）、`clamp_chars`、`note_hint`（`#` 补全 hint）、`term_from_path`、`note_body_parts`（正文首句为定义，`来源：X · 日期` 行给来源/登记日）、`parse_entries`（Markdown 表格，表头须含 词条/term/术语）、`strip_term_brackets`、ASCII 边界 `ascii_word_cont/lead/trail`（`rumi` 不命中 `rumi_task`，句读不算词）、`eq_ignore_case`/`starts_with_ignore_case`、`marked_term_at`（`【…】`）、`hash_term_start`（排除行首 ATX 标题）、`GlossaryIndex`（按 term 字符数降序排序去重、首字符折叠分桶 `by_first`、`fingerprint` 用 DefaultHasher；`match_at` 最长优先匹配）。测试覆盖最长匹配、Unicode 大小写折叠（İş/K）与边界。
- 上下游：依赖 `super::links::{parse_link, DictLink}`、`crate::agent::rule_notes::split_frontmatter`；被 `client/tui/dictionary.rs`、`client/tui/input.rs`、`client/tui/transcript.rs` 等使用。

### `src/presentation/links.rs`
- 职责：链接语义中枢：只做内置识别——`rumi-note:`/`rumi-task:`/`rumi-cron:`/裸 URL/任务号/笔记名/cron 名称；执行器注入的外部链接规则（`LinkResolver`）已移除，规则只认白名单 scheme。
- 关键类型/函数/常量：`LinkKind`（Url/Note/Task/Cron/Cmd/Other(String)）、`DictLink{kind,target}`、`parse_link`（`kind:target`，可带 `link:` 前缀，目标禁控制字符）、`dict_link_from_dest`（Markdown 目的地入口，只认内置 scheme）、`builtin_dest`（`%20` 还原空格）、`task_id_at`（首段 ≥6 位小写 hex 且含字母 + `-` + 1–6 位 hex，两侧非词字符，`2026-12-04` 不误认）、`cron_id_at`（`c-` + 任务号形，两侧非词字符）、`note_name_at`（前缀 `R-/P-/A-/Archive-`）、`cron_name_at`、`url_at`、`bare_link_at`/`builtin_bare_at`。
- 上下游：依赖 `regex`、`url`、`serde`；被 `client/tui/`（notes/tasks/transcript/markdown/input/state）、`agent/llm.rs`、`agent/rig_rmcp.rs`、`glossary.rs` 使用。

### `src/presentation/markdown.rs`
- 职责：显示用 Markdown 预处理：把 AVG 式双链 `[[笔记名]]` 归一成 `[名](<rumi-note:名>)` 再交 pulldown-cmark 解析（启用 TABLES/STRIKETHROUGH/TASKLISTS，TextMergeStream 合并文本事件）；围栏代码块内原样保留。
- 关键类型/函数/常量：`DisplayMarkdown<'a>(Cow<'a, str>)`、`new`、`events`、`normalize_note_links`（```/~~~ 围栏开关；名字为空或含 `[]\n\r` 不当链接；尖括号包住目标防空格截断）、`strip_emoji`（TUI 与详情渲染共用的 emoji 过滤）、`short_url_label`（长 URL 缩短显示）、`heading_matches_note_name`（标题是否命中笔记名）。测试验证双链解析与围栏内字面保留。
- 上下游：依赖 `pulldown_cmark`；被 `client/tui/markdown.rs`、`presentation/table.rs`（测试）等渲染路径使用；产物链接经 `links::dict_link_from_dest` 分类。

### `src/presentation/reply.rs`
- 职责：回复口径与 `<think>` 块剥离：`REPLY_STYLE` 只保留一句常驻风格（「回复先给结果和下一步，用自然中文。」），不再把禁用词表和状态映射塞进提示；`final_text` 去掉成对 think 块（未闭合保留），`split_reasoning` 把 think 内容拆成 reasoning 列表（未闭合也收进）。
- 关键类型/函数/常量：`REPLY_STYLE: &str`、`REPLY_BANNED_TERMS`（扫描用内部词、机制名与执行器名表：任务卡/轮次/交接/收尾/结案/回执等内部词，AIDE/dsh/copilot/cron/defer 等名称，以及账本/工作区/派单/口径卡/自动复查；与提示词解耦，纯 ASCII 词按大小写不敏感的词边界匹配）、`final_text`、`split_reasoning`、`trim_owned`（原地截断复用缓冲，测试断言指针不变）、`remove_think_blocks`（`keep_unclosed` 区分两种口径）、`reply_style_hits`/`warn_reply_style`（回复出口扫描：内部词/机制名、裸卡号与裸 cron 编号，跳过 Markdown 链接目的地与 URL；命中只写服务日志提醒，不改正文也不拦截拒发）。状态词映射由 TUI/展示层负责。
- 上下游：经 `presentation/mod.rs` re-export；被 `agent/rig_loop.rs`（聊天回复与短回执出口）与 `prompts/system.rs`（短 REPLY_STYLE 进常驻提示）使用。

### `src/presentation/table.rs`
- 职责：把工具返回的结构化 JSON 按 `TableIntent`（rows 路径 + 标题 + 列映射）渲染成 Markdown 表格：字节预算内逐字写入，单元格字面转义（控制字符换空格、ASCII 标点加 `\`），超预算或列全不匹配返回 None 走原始文本回落。
- 关键类型/函数/常量：`TableIntent`（Deserialize：rows/title/columns）、`Column`（key/label）、`markdown`（列数限 `(1..=8)`；可复用已解析的 `unchanged_structure`）、`render`（标题行含 page/total 分页信息；空 rows 输出「本页没有记录。」；String/Bool/Number 可显示，Null/缺失显 `—`，其他类型整体放弃；structure 路径的 f64 走 JSON round trip 保持与文本路径一致）、`TableOutput`（实现 `fmt::Write`，`write_str`/`literal` 按 `limit` 字节硬截）。测试验证单元格不被当 markup、转义后字节计数与 fallback。
- 上下游：依赖 `serde`/`serde_json`；经 `presentation/mod.rs` re-export `TableIntent`；被 `agent/rig_rmcp.rs`、`agent/llm.rs` 等工具结果呈现路径使用。

### `src/security/mod.rs`
- 职责：安全模块门面，仅声明 `pub(crate) mod log_redaction;`与 `pub(crate) mod perm;`。
- 关键类型/函数/常量：无。
- 上下游：被 `crate::security::perm` / `crate::security::log_redaction` 路径的所有调用方间接使用（agent、hub、cli、executor）。

### `src/security/log_redaction.rs`
- 职责：日志脱敏，两档口径：Gateway（LLM 网关日志）与 Tool（工具回执）。按行处理：敏感头整值替换 `[REDACTED]`，键值/前缀型密钥截到各自边界；Tool 档额外把 URL 整体替换 `[url]` 并多认 `magic_link=`、`x-auth-secret:`、`token:`。无改动时返回 `Cow::Borrowed` 零拷贝。
- 关键类型/函数/常量：`HEADERS`（authorization:/proxy-authorization:/cookie:/set-cookie:/x-api-key:/api-key:/x-rumi-token: 共 7 项）、`KEYS`（api_key=/apikey=/token=/password=/secret= 共 5 项）、`PREFIXES`（Bearer /bearer /sk-/ghp_/github_pat_/xoxb-/xoxp- 共 7 项）、`LogKind`；`gateway_log`、`tool_log`、`tool_log_owned`（无改动复用原 String，测试断言指针）、`tool_log_view`、`redact`（逐行）、`redact_line`、边界函数 `gateway_key_end`/`gateway_prefix_end`/`tool_prefix_end`（gateway 的 sk- 值可含 `/`，tool 的到 `/` 即止等差异）、`redact_value`（循环替换全部出现）、`redact_urls`（http/https/ws/wss 大小写不敏感）。测试覆盖两档边界差异、借用零拷贝、CRLF 归一。
- 上下游：无 crate 内依赖（纯 std）；被 `agent/llm.rs`（gateway_log）、`agent/rig_hook.rs`、`agent/rig_rmcp.rs`、`hub/dispatch/mention.rs`（tool_log*）使用。

### `src/security/perm.rs`
- 职责：工具权限判定中心。执行端每次工具调用（`permission.request`/`permission.requested`）由 `reply` 决定放行/拒绝：先过硬拒黑名单（shell 命令解析），再按 lane（Task/Session）的 allow 名单 glob 匹配，最后按 lane 的 `shell` 命令前缀规则核对每个子命令。白名单只读 `{data}/rumi.config.json` 的 `permissions` 节；无配置时任务 AllowAll、会话用安全默认名单；配置写坏（含节顶层旧 `shell` 字段）一律 Broken 全拒。另提供任务进程标识与 CLI 拒绝、MCP 服务器门、读路径额外根目录。
- 关键类型/函数/常量（按功能块）：
  - 常量与任务标识：`TOOL_ROOTS_SECTION`（取 `config::TOOL_ROOTS.0`）、`TASK_ENV: &str = "RUMI_TASK_EXECUTION"`、`MAX_RULES: usize = 64`、`MAX_RULE_CHARS: usize = 128`、`MAX_STARS: usize = 8`、shell 嵌套深度上限 `depth > 8`、请求对象递归深度上限 `depth > 3`。
  - lane 与策略：`in_task_process`、`task_cli_denial`、`Lane{Task,Session}`与 `for_turn`（chat/foreground 为 Session，其余为 Task）、`PermissionPolicy` trait、`Policy{AllowAll,AllowList{patterns,shell},Broken}`（`allow` 在 `shell` 规则非空时放行 shell/bash 名字）、`default_for_lane`（Session 默认 `["rumi_task","rumi_cron"]`；编码工具要显式放行，不再含 `read`/`search`）、`describe`（附 shell 命令规则）、`load`（只读 `config::section(PERMISSIONS)`）、`coding_tool_extra_roots`（`tool_roots` 节写坏只忽略该项不影响权限）。
  - MCP 门：`explicitly_allows_mcp_server`（服务器须字面点名或非空前缀+`*`；`mcp`/`mcp/*`/`mcp/**` 不开门）、`allows_mcp_tool`、`may_allow_mcp_server`（目录查询前的粗筛）、`explicitly_allows`。
  - 配置解析：`section_policy`、`resolve_lane_policy`（lane 节只认 allow 数组与可选 shell 数组；未知字段 Broken；缺 lane 节回落共享 allow，两者皆无 Broken）、`parse_shell_rules`（命令前缀字符串数组，沿用 64/128/8 上限）、`parse_value`（`{"allow":[...]}` 或裸数组）、`obsolete_shell_policy`（节顶层旧 shell 字段 fail-closed 给迁移指引）、`parse_allow`/`parse_allow_with`。
  - 判定与硬拒：`Reply{result,denial}`（approve-once/reject JSON）、`reply`、`hard_denial`、`shell_denial`（引号/转义不完整拒绝；sh/bash/zsh/dash/ksh 的 `-c` 脚本递归核对）、`command_denial`（`rumi channel` 子命令已移除，仍一律拒；`rumi config` 非 `--help` 拒；禁拉 TUI；pkill/killall 拒绝；kill 仅确定性单 PID 且核对目标不是本地 Hub 进程）、`shell_rule_denial`、`command_rule_denial`（lane `shell` 规则非空时逐子命令核对，`sh -c` 递归 ≤8 层，拒绝语带允许规则）、`rule_matches`（按空白切 token 前缀匹配，首 token 比命令名，逐 token `*` 通配）、`kill_targets`（拒 pid 0/进程组/非数字）、`launches_rumi_tui`、`touches_local_hub_restart`（kill/pkill/killall 且 token 含 `rumi`；任一 token 含 `org.rumi.hub`；`rumi __reload-hub`；非 `--help` 时出现 `/reload`／`/restart` 或 `rumi update`；`rumi serve`）、`first_rumi_subcommand`（跳过带值选项）、`rumi_option_takes_value`、`rumi_help_flag`、`unwrapped_command`（剥 env/command/exec/nohup/VAR= 前缀）、`shell_tokens`（按 `;&|` 与空白切分多命令；识别 heredoc：`<<[-] ['"]定界符['"]` 的正文是数据不按 shell 引号分词，未终止拒；未引号定界符正文里的 `$(…)`/反引号命令替换片段仍递归过硬约束）。
  - 请求抽取与匹配：`inspect`（toolName/tool/mcpToolName/serverName/kind 的键集合；`custom-tool`/`custom_tool` 互认）、`normalize`（trim+小写，含 `custom-tool` 归一）、`request_objects`/`collect_objects`（沿 permissionRequest/request/data/params 下钻 ≤3 层）、`expand`（别名互认 shell/bash、write/edit、read/view、url、mcp、custom-tool、hook）、`listed`/`normalize`（trim+小写）、`glob_match`（递归 `*` 通配）。
  - 测试：permissions 节权威、lane 覆盖不互通、MCP 点名/前缀通配边界、tool_roots 只认合并配置、CLI 与 shell 硬拒共用分类、会话 lane 无 `shell` 规则时不做子白名单、lane `shell` 规则开放并收口命令（含串联/替换/`sh -c`/写坏 fail-closed）、节顶层旧 shell 配置 fail-closed。
- 上下游：依赖 `crate::config`（section/PERMISSIONS/TOOL_ROOTS/CONFIG_FILE）、`crate::cli::{entry_command, EntryCommand, data_dir}`、`crate::client::device::collect_runtime_processes`、`serde_json`；被 `agent/llm.rs`、`agent/rig_loop.rs`、`agent/rig_rmcp.rs`、`agent/tools/*`、`executor.rs`、`hub/jobs.rs`、`hub/presence.rs`、`hub/dispatch/mention.rs`、`cli/mod.rs` 使用。
