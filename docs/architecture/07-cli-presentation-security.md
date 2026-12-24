# 07 · CLI、呈现层与权限安全

本册覆盖命令行入口 cli 全部 7 个文件、呈现层 presentation 全部 6 个文件、权限安全 security 全部 3 个文件。
本组覆盖 rumi 的三块外围支撑：`src/cli/` 是进程入口与本机运维命令（参数解析、数据目录、hub 拉起/重启、配置迁移、launchd 服务、设备与人工通道维护）；`src/presentation/` 是与 UI 状态无关的回复口径与文本语义（词条、链接、Markdown、表格）；`src/security/` 提供工具权限判定（lane 分档 + 硬拒黑名单）与日志脱敏。三者共同点：都以显式命令与结构化数据为准，权限与配置写坏时一律 fail-closed。

### `src/cli/mod.rs`
- 职责：CLI 总入口。解析 argv 分流到子命令（update/config/channel/executor/device/service 等）或三种运行形态（TUI 客户端、`serve` 前台 hub、`runner` 无界面执行端）；负责数据目录解析、prefer-hub 偏好回落、口令选择、本机 hub 自动拉起与 `/reload` 重启、过期 runner 重启。
- 关键类型/函数/常量（按功能块）：
  - 入口与分流：`Args`、`EntryCommand` 枚举（含 `Removed(&'static str)`）、`entry_command`、`removed_command`（fix/task/jobs/cron/prefs/agent 已移除并给替代话术）、`run`（先查 `security::perm::in_task_process` 拒绝任务进程拉 TUI）、`executor_entry`、`version_text`。
  - 常量：`DEFAULT_CLIENT_HOST: &str = "127.0.0.1"`、`DEFAULT_HUB_BIND_HOST: &str = "0.0.0.0"`、`HUB_OUTPUT_LOG: &str = "hub.stdout.log"`、`HUB_START_TIMEOUT: Duration = 30s`、`HUB_START_POLL_INTERVAL: Duration = 50ms`、`SIGTERM: i32 = 15`、`SIGKILL: i32 = 9`、`ACTIVE_JOB_WINDOW_MS: u64 = 6*60*60*1000`（1210 小时）、`LOOPBACK_HUB_DETECT_TIMEOUT: Duration = 200ms`、`REMOTE_HUB_DETECT_TIMEOUT: Duration = 3000ms`；默认端口 `port: 8787`、`http_port: 0` 在 `parse_args_from`。
  - 参数与数据目录：`parse_args_from`（serve/runner 互斥、--token-file 仅 serve/runner、--service 仅 runner 且不收临时连接参数）、`client_args_with_preferred_hub`（send/result 注入偏好 host/port/token）、`normalized_token`、`auto_local_loopback_token`（回环且无显式口令时先 `config::hub_token` 再 `{data}/token`）、`read_trimmed_token_file`、`data_dir`（优先级 `--data` > `RUMI_DATA` > `$HOME/.rumi` > `data`）、`print_help`。
  - hub 拉起与元数据：`ensure_hub`（回环才自动拉起，任务进程拒绝）、`auto_spawned_hub_launch`、`wait_for_hub_ready`、`start_and_wait`、`HubMeta`（pid/exe/build/launch）、`HubLaunch`、`hub_meta_path`（`{data}/hub.json`）、`write_hub_meta`（tmp+rename 原子写）、`read_hub_meta`、`publish_hub_meta`、`remove_own_hub_meta`、`build_stamp`（mtime 毫秒+文件大小）、`exe_build`、`hub_is_old`（同 exe 不同 build 才算旧）、`note_stale_hub`与 `HUB_NOTE`/`take_hub_note`（旧 hub 只提示不自动重启）。
  - hub 重启与运行任务判定：`reload_hub_force`→ `reload_hub_ex`（18787 受保护、仅回环、须有官方 launch 配置且端口相符）、`stop_hub`（SIGTERM 等 3s 再 SIGKILL 等 1s）、`wait_port_free`、`signal_pid`（排除 pid≤1 和自己）、`job_is_running`（phase 为 inflight/thinking/streaming/pulse/note 且 6 小时内更新）、`active_running_jobs`（查 ledger）、`wait_serve_stop`（Ctrl-C/SIGTERM，退出前 sleep 400ms 收尾）。
  - runner 重启：`split_command_tokens`、`command_option`、`process_runner_restart_plan`、`wait_runner_lock_free/taken`（`runner.lock` 文件锁，50ms 轮询）、`spawn_runner`（setsid 脱离）、`restart_outdated_runners`（核对 started_at 防 PID 替换，SIGTERM 后等锁 6s、新进程接管锁 2s）、`restart_self`（unix 用 exec）。
  - update：`UpdateArgs`/`parse_update_args`（仅 --restart 与 --help）、`update_entry`（委托 `crate::update::run_with_options`）。
  - 连接探测与 spawn：`is_loopback`（127.0.0.1/localhost/::1）、`can_connect`、`spawn_serve`、`serve_command`（口令写 `{data}/hub.token` 0600，经 `--token-file` 传递不进 argv；stdout/stderr 共用 `log/service/hub.stdout.log`；setsid）。
  - 测试：`parse_update_args_tests`、`hub_start_tests`。
- 上下游：依赖 `crate::client::tui`/`client::runner`/`client::device`（偏好与进程表）、`crate::hub::start_hub`、`crate::update`、`crate::ledger`、`crate::config`、`crate::security::perm`、`crate::presentation::links::install`（启动时装执行器链接规则）、`crate::executor::load_link_resolver`、`rumi_core::protocol`；被 `src/lib.rs`（run 入口）、`client/tui/mod.rs`（ensure_hub/reload/take_hub_note/active_running_jobs）、`client/send.rs`、`update.rs`（restart_outdated_runners）、`security/perm.rs`（entry_command/data_dir/is_loopback 复用分类）、`repo_policy.rs`、`notify.rs` 等使用。

### `src/cli/config.rs`
- 职责：`rumi config show|migrate` 子命令。show 打印四个配置节与三个密钥各自由哪份文件生效；migrate 把 `prefer-hub.json`/`notify.json` 整份并入 `rumi.config.json`，`llm.json` 中 rumi 自身参数并入 `runtime` 节（LLM 连接参数留原地），三个旧密钥文件值复制进 `rumi.key`（0600），旧密钥文件原地保留。
- 关键类型/函数/常量：`USAGE`、`moved_files`（SECTIONS 中除 RUNTIME 外有旧文件的节）、`entry`（返回进程退出码 0/1/2）、`migrate`（目标已存在拒绝除非 `--force`；先经 `backups::Batch(Kind::ConfigMigration)` 备份到 `log/backups/config-migrate/` 再改文件，备份失败不动原配置；force 时连被替换的新文件也备份）、`read_optional`、`pretty`、`write_private`（临时文件 create_new + rename，private 时 unix mode 0600）。测试覆盖迁移、拒绝覆盖、force 备份权限（批目录 0700、密钥 0600）、备份不可用保原文件。
- 上下游：依赖 `crate::config`（config_path/key_path/describe_sources/SECTIONS/RUNTIME/RUNTIME_FIELDS/KEY_SOURCES/read_legacy_key）、`crate::backups`、`crate::cli::data_dir`、`rumi_core::protocol::nid`；被 `cli/mod.rs` 的 `Config` 分流调用；`security/perm.rs` 硬拒任务进程调用 `rumi config`（--help 除外）。

### `src/cli/device.rs`
- 职责：`rumi device` 子命令：sync（读 `tailscale status --json` 把设备名写入 linked-devices.json，保留 roles）、list、status（Hub 汇总源码/release/进程）、tunnel-connect/tunnel-status（委托 hub_tunnel）、role set/add/remove（设备通用职能标签）。
- 关键类型/函数/常量：`entry`（手写 argv 解析；端口参数校验 1–65535 且仅 tunnel-connect 可用）、`sync_tailscale`、`run_status`（外部命令 `tailscale status --json`，stderr 截 2000 字节）、`labels_from_status`（Self+Peer 收集进 BTreeSet 去重排序）、`collect_label`、`node_label`（HostName 优先，否则 DNSName 首段，经 `normalize_device` 归一）。无本地数值常量（2000 为 `clip_output` 实参）。
- 上下游：依赖 `crate::client::device`（linked_devices_path/load/save/roles/normalize）、`crate::device_rpc::device_status`、`crate::hub_tunnel`、`crate::process_util::clip_output`、`crate::cli::data_dir`；被 `cli/mod.rs` 的 `Device` 分流调用。

### `src/cli/service.rs`
- 职责：`rumi service install|uninstall|status [hub|runner]`，仅 macOS：生成用户级 LaunchAgent plist 并用 launchctl bootout/bootstrap/kickstart 安装 hub 或 runner 守护；hub 带 KeepAlive，runner 不带（断线重连由进程内负责，launchd 只管开机拉起）。
- 关键类型/函数/常量：`HUB_LABEL: &str = "org.rumi.hub"`、`RUNNER_LABEL: &str = "org.rumi.runner"`、`Action`/`Target` 枚举、`ServiceArgs`（默认 port 8787、http_port 0）、`ServiceSpec`、`entry`、`parse_args`（install hub 未显式 --host 时改 0.0.0.0）、`install`、`uninstall`、`status`、`build_spec`（hub 走 `--token-file`；runner 先读 prefer-hub 再 `runner::login` 拿名字）、`resolve_token_file_for_hub/runner`（回落 `{data}/hub.token`、`{data}/runner.token`）、`write_secret_file`（tmp+rename，0600）、`plist_xml`（XML 转义、注入 HOME/PATH、日志 `{data}/{hub|runner}.stdout.log`/`.stderr.log`）、`launch_agent_plist_path`（`~/Library/LaunchAgents/{label}.plist`）、`launchd_domain`（`gui/{uid}`）、`launchctl_list`/`parse_launchctl_pid`/`launchctl`（stderr 截 2000）、`clip_utf8`、`ensure_macos`。
- 上下游：依赖 `crate::client::runner::login`、`crate::client::ClientOpts`、`crate::client::device::load_preferred_hub`、`crate::cli::{data_dir, DEFAULT_CLIENT_HOST, DEFAULT_HUB_BIND_HOST}`；被 `cli/mod.rs` 的 `Service` 分流调用；`HUB_LABEL` 被 `security/perm.rs::touches_local_hub_restart` 用于硬拒触碰 hub 守护的命令。

### `src/cli/room_result.rs`
- 职责：`rumi result <id>`：静默连接 hub，用 `ClientMsg::RoomResult` 按 offset 分页拉取房间长回复全文写到 stdout；防续读位置不前进的死循环。
- 关键类型/函数/常量：`entry`（唯一函数；默认 host 127.0.0.1、port 8787；连接与每页请求均 10s 超时（`Duration::from_secs(10)`）；`next_offset` 未前进报错，`None` 结束）。
- 上下游：依赖 `rumi_core::client::Client`（connect_silent）与 `rumi_core::protocol::{ClientMsg, ServerMsg}`；被 `cli/mod.rs` 的 `Result` 分流调用；host/port/token 由 `client_args_with_preferred_hub` 预先注入偏好。

### `src/cli/channel/mod.rs`
- 职责：`rumi channel <cron|reach>` 人工通道维护入口：从 stdin 读一个 JSON 对象（TTY 直接拒绝），cron 转 `cron::call`，reach 转 `crate::reach` 查可达性。模型与任务执行进程被 `security/perm.rs` 硬拒调用此入口（模型侧走 `rumi_reach` 工具）。
- 关键类型/函数/常量：`HELP`（列出 cron 的 list/show/create/update/run/dry/pause/resume/delete/builtin 与归档 clean_* 动作）、`entry`（仅接受 `[channel]` 或 `[channel,--data,dir]`）、`reach`（`deny_unknown_fields` 的 Args{target}；无 target 转 `crate::reach::list`，有 target 转 `crate::reach::probe`；hub→ssh 回落策略已收进 `src/reach.rs`，本文件不再自持路由）。
- 上下游：依赖 `crate::reach`、`super::data_dir`、`crate::set_data`；被 `cli/mod.rs` 的 `Channel` 分流调用；`perm.rs::command_denial` 对 `rumi channel` 一律拒绝（人工专用）。

### `src/cli/channel/cron.rs`
- 职责：channel cron 的实现：定时定义的 CRUD/控制走 hub RPC（`CronSave`/`CronControl`），本地只读 `log/` 下的定义做 list/show/patch 预演；另承担归档维护四步 clean_plan/clean_archive/clean_verify/clean_remove（先校验、hub 逐卡删除成功后才移除源文件）。
- 关键类型/函数/常量：`WAIT: Duration = 10s`、`Action` 枚举 14 种与 `Action::parse`、`Args`（`deny_unknown_fields`：action/id/from/date/name/def/patch）、`call`（create/update 补 from（缺省取 def.created_by.from），update 用 `edit::update_def` 本地预演再 `with_update_receipt`；builtin 仅 `daily-archive` 模板（`ledger::archive_clean::builtin`）；clean_archive 默认日期取 `Asia/Shanghai`；clean_remove 先 `verify` 再逐卡 `TaskControl::Delete`，失败即停）、`require_id`、`archive_root`（`{data}/log/archive/{date}`，日期仅允许数字和 `-`）、`request`（`rpc_target` + `connect_silent`，等 `ServerMsg::Ok` 登录后发消息，收 `Sys` 作为回执；旧 hub 不认 cron 消息时报需升级）。
- 上下游：依赖 `rumi_core::client/protocol`（CronAction/TaskAction）、`crate::integrations::cron::{self, edit}`、`crate::ledger::archive_clean`、`crate::client::device::rpc_target`、`crate::data_dir_or_default`；被 `channel/mod.rs` 调用。

### `src/presentation/mod.rs`
- 职责：呈现层门面：声明 glossary/links/markdown/reply/table 五个子模块，re-export `final_text`/`split_reasoning`/`trim_owned`/`REPLY_STYLE`/`TableIntent`；定位是「共享回复呈现：输出约定与文本语义，不含 UI 状态」。
- 关键类型/函数/常量：`pub(crate) use reply::{final_text, split_reasoning, trim_owned, REPLY_STYLE}`、`pub(crate) use table::TableIntent`；glossary/links/markdown 为 pub(crate) 模块，reply/table 私有仅经 re-export。
- 上下游：被 `src/agent/`（llm/rig_loop/rig_hook）、`src/prompts/system.rs`、`src/client/tui/` 各视图、`src/cli/mod.rs`（links::install）使用。

### `src/presentation/glossary.rs`
- 职责：词条（字典）语义：从 `R-*.md` 笔记（frontmatter `entry: true`）与 Markdown 表格解析 `DictEntry`；提供大小写不敏感、ASCII 词边界约束的最长匹配索引 `GlossaryIndex`，以及 `【词条】`/`#词条` 标记识别，供 TUI 弹窗与补全使用。
- 关键类型/函数/常量：`ENTRY_PREFIX: &str = "R-"`、`ENTRY_EXT: &str = ".md"`、`DEFINITION_MAX_CHARS: usize = 48`（定义/hint 截断上限，超出末位换省略号）；`DictEntry`（term/definition/source/registered/link）、`entry_from_note`（定义优先 frontmatter `summary:` 第一分句，来源标「规则摘要」）、`summary_definition`（按 `，。` 切首句）、`clamp_chars`、`note_hint`（`#` 补全 hint）、`term_from_path`、`note_body_parts`（正文首句为定义，`来源：X · 日期` 行给来源/登记日）、`parse_entries`（Markdown 表格，表头须含 词条/term/术语）、`strip_term_brackets`、ASCII 边界 `ascii_word_cont/lead/trail`（`rumi` 不命中 `rumi_task`，句读不算词）、`eq_ignore_case`/`starts_with_ignore_case`、`marked_term_at`（`【…】`）、`hash_term_start`（排除行首 ATX 标题）、`GlossaryIndex`（按 term 字符数降序排序去重、首字符折叠分桶 `by_first`、`fingerprint` 用 DefaultHasher；`match_at` 最长优先匹配）。测试覆盖最长匹配、Unicode 大小写折叠（İş/K）与边界。
- 上下游：依赖 `super::links::{parse_link, DictLink}`、`crate::agent::rule_notes::split_frontmatter`；被 `client/tui/dictionary.rs`、`client/tui/input.rs`、`client/tui/transcript.rs` 等使用。

### `src/presentation/links.rs`
- 职责：链接语义中枢：内置识别 `rumi-note:`/`rumi-task:`/裸 URL/任务号/笔记名，叠加执行器注入的 `LinkResolver` 规则（prefix/regex → URL 模板）；规则产物受 scheme 白名单约束，执行器规则优先于内置解析，同文本命中多条时最晚声明者胜。
- 关键类型/函数/常量：`ALLOWED_SCHEMES: [&str; 5] = ["http", "https", "rumi-note", "rumi-task", "rumi-cron"]`；`LinkKind`（Url/Note/Task/External/Cmd/ExecutorActionConfirm/Other）、`DictLink`、`LinkRule`（serde `match`+pattern+url_template）、`MatchKind`（Prefix/Regex）、`CompiledRule`（bare/exact 两条锚定正则）、`LinkResolver`与全局 `RESOLVER: OnceLock`、`install`（cli 启动时调用一次）、`add`（模板必须以白名单 scheme 开头，http/https 须 `scheme://`，模式不得匹配空文本）、`resolve`（`rev` 后声明优先；捕获组 expand 进模板）、`dest`/`rule_at`、`link_from_rule_url`（产物禁控制字符/空白；http(s) 经 `url::Url` 校验 host 非空且无用户名密码）、`dict_link_from_frontmatter`（只认 note/task/url）、`parse_link`（`kind:target`，可带 `link:` 前缀）、`dict_link_from_dest`（Markdown 目的地入口）、`builtin_dest`（`%20` 还原空格）、`task_id_at`（首段 ≥6 位小写 hex 且含字母 + `-` + 1–6 位 hex，两侧非词字符，`2026-12-04` 不误认）、`note_name_at`（前缀 `R-/P-/A-/Archive-`，可带 `.md`）、`url_at`（到空白/非 ASCII 止，剪尾部标点 `.，:!?)]}`）、`bare_link_at`/`rule_link_at`/`rule_code_link`/`builtin_bare_at`。测试覆盖规则优先、scheme 负对照（javascript:/data:/file: 等一律不产链接）、`REQ_(\d+)` → `https://tracker.example.test/req/$1` 运行时规则、后声明覆盖。
- 上下游：依赖 `regex`、`url`、`serde`；`install` 由 `cli/mod.rs` 用 `crate::executor::load_link_resolver` 注入；被 `client/tui/`（notes/tasks/transcript/markdown/input/state）、`agent/llm.rs`、`agent/rig_rmcp.rs`、`executor.rs`、`glossary.rs` 使用。

### `src/presentation/markdown.rs`
- 职责：显示用 Markdown 预处理：把 AVG 式双链 `[[笔记名]]` 归一成 `[名](<rumi-note:名>)` 再交 pulldown-cmark 解析（启用 TABLES/STRIKETHROUGH/TASKLISTS，TextMergeStream 合并文本事件）；围栏代码块内原样保留。
- 关键类型/函数/常量：`DisplayMarkdown<'a>(Cow<'a, str>)`、`new`、`events`、`normalize_note_links`（```/~~~ 围栏开关；名字为空或含 `[]\n\r` 不当链接；尖括号包住目标防空格截断）、`strip_emoji`（TUI 与详情渲染共用的 emoji 过滤）、`short_url_label`（长 URL 缩短显示）、`heading_matches_note_name`（标题是否命中笔记名）。测试验证双链解析与围栏内字面保留。
- 上下游：依赖 `pulldown_cmark`；被 `client/tui/markdown.rs`、`presentation/table.rs`（测试）等渲染路径使用；产物链接经 `links::dict_link_from_dest` 分类。

### `src/presentation/reply.rs`
- 职责：回复口径与 `<think>` 块剥离：`REPLY_STYLE` 是注入提示词的中文输出约定（先结论、短答一段、少标题表格、代码用反引号/围栏、常规答复不超 300 字；提到任务卡不写裸卡号，一律用 `[卡标题](rumi-task:<卡号>)` Markdown 链接、链接文字用标题）；`final_text` 去掉成对 think 块（未闭合保留），`split_reasoning` 把 think 内容拆成 reasoning 列表（未闭合也收进）。
- 关键类型/函数/常量：`REPLY_STYLE: &str`、`final_text`、`split_reasoning`、`trim_owned`（原地截断复用缓冲，测试断言指针不变）、`remove_think_blocks`（`keep_unclosed` 区分两种口径）。测试覆盖缓冲复用与未闭合块行为。
- 上下游：经 `presentation/mod.rs` re-export；被 `agent/llm.rs`、`agent/rig_loop.rs`、`agent/rig_hook.rs`、`prompts/system.rs`（REPLY_STYLE 进系统提示）使用。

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
  - lane 与策略：`in_task_process`、`task_cli_denial`、`Lane{Task,Session}`与 `for_turn`（chat/foreground 为 Session，其余为 Task）、`PermissionPolicy` trait、`Policy{AllowAll,AllowList{patterns,shell},Broken}`（`allow` 在 `shell` 规则非空时放行 shell/bash 名字）、`default_for_lane`（Session 默认 `["rumi_task","rumi_executor","rumi_cron","rumi_skill","rumi_reach"]`，不再含 `read`/`search`）、`describe`（附 shell 命令规则）、`load`（只读 `config::section(PERMISSIONS)`）、`coding_tool_extra_roots`（`tool_roots` 节写坏只忽略该项不影响权限）。
  - MCP 门：`explicitly_allows_mcp_server`（服务器须字面点名或非空前缀+`*`；`mcp`/`mcp/*`/`mcp/**` 不开门）、`allows_mcp_tool`、`may_allow_mcp_server`（目录查询前的粗筛）、`explicitly_allows`。
  - 配置解析：`section_policy`、`resolve_lane_policy`（lane 节只认 allow 数组与可选 shell 数组；未知字段 Broken；缺 lane 节回落共享 allow，两者皆无 Broken）、`parse_shell_rules`（命令前缀字符串数组，沿用 64/128/8 上限）、`parse_value`（`{"allow":[...]}` 或裸数组）、`obsolete_shell_policy`（节顶层旧 shell 字段 fail-closed 给迁移指引）、`parse_allow`/`parse_allow_with`。
  - 判定与硬拒：`Reply{result,denial}`（approve-once/reject JSON）、`reply`、`hard_denial`、`shell_denial`（引号/转义不完整拒绝；sh/bash/zsh/dash/ksh 的 `-c` 脚本递归核对）、`command_denial`（rumi channel/config/executor/notify 人工专用（--help 除外）；禁拉 TUI；禁 hub 重启类；pkill/killall 拒绝；kill 仅确定性单 PID 且核对非本地 hub）、`shell_rule_denial`、`command_rule_denial`（lane `shell` 规则非空时逐子命令核对，`sh -c` 递归 ≤8 层，拒绝语带允许规则）、`rule_matches`（按空白切 token 前缀匹配，首 token 比命令名，逐 token `*` 通配）、`kill_targets`（拒 pid 0/进程组/非数字）、`launches_rumi_tui`、`touches_local_hub_restart`（kill*+rumi、HUB_LABEL、__reload-hub、/reload、/restart、update、service 非 status、serve）、`first_rumi_subcommand`（跳过带值选项）、`rumi_option_takes_value`、`rumi_help_flag`、`unwrapped_command`（剥 env/command/exec/nohup/VAR= 前缀）、`shell_tokens`（按 `;&|` 与空白切分多命令；识别 heredoc：`<<[-] ['"]定界符['"]` 的正文是数据不按 shell 引号分词，未终止拒；未引号定界符正文里的 `$(…)`/反引号命令替换片段仍递归过硬约束）。
  - 请求抽取与匹配：`inspect`（toolName/tool/mcpToolName/serverName/kind → 键集合）、`custom_tool_name`、`request_objects`/`collect_objects`（沿 permissionRequest/request/data/params 下钻 ≤3 层）、`expand`（别名互认 shell/bash、write/edit、read/view、url、mcp、custom-tool、hook）、`listed`/`normalize`（trim+小写）、`glob_match`（递归 `*` 通配）。
  - 测试：permissions 节权威、lane 覆盖不互通、MCP 点名/前缀通配边界、tool_roots 只认合并配置、CLI 与 shell 硬拒共用分类、会话 lane 无 `shell` 规则时不做子白名单、lane `shell` 规则开放并收口命令（含串联/替换/`sh -c`/写坏 fail-closed）、节顶层旧 shell 配置 fail-closed。
- 上下游：依赖 `crate::config`（section/PERMISSIONS/TOOL_ROOTS/CONFIG_FILE）、`crate::cli::{entry_command, EntryCommand, data_dir, service::HUB_LABEL}`、`crate::client::device::collect_runtime_processes`、`serde_json`；被 `agent/llm.rs`、`agent/rig_loop.rs`、`agent/rig_rmcp.rs`、`agent/tools/*`、`executor.rs`、`executor/process.rs`、`hub/jobs.rs`、`hub/presence.rs`、`hub/dispatch/mention.rs`、`cli/mod.rs` 使用。
