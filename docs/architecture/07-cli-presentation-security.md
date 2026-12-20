# 07 · CLI、呈现层与权限安全

本册覆盖命令行入口 cli 全部 7 个文件、呈现层 presentation 全部 6 个文件、权限安全 security 全部 3 个文件，共 16 个条目。
本组覆盖 rumi 的三块外围支撑：`src/cli/` 是进程入口与本机运维命令（参数解析、数据目录、hub 拉起/重启、配置迁移、launchd 服务、设备与人工通道维护）；`src/presentation/` 是与 UI 状态无关的回复口径与文本语义（词条、链接、Markdown、表格）；`src/security/` 提供工具权限判定（lane 分档 + 硬拒黑名单）与日志脱敏。三者共同点：都以显式命令与结构化数据为准，权限与配置写坏时一律 fail-closed。

### `src/cli/mod.rs`（1470 行）
- 读取深度：全文读取（1–1470 行，分页 1–630、631–1104、1040–1470，重叠段核对无缺口）。
- 职责：CLI 总入口。解析 argv 分流到子命令（update/config/channel/executor/device/service 等）或三种运行形态（TUI 客户端、`serve` 前台 hub、`runner` 无界面执行端）；负责数据目录解析、prefer-hub 偏好回落、口令选择、本机 hub 自动拉起与 `/reload` 重启、过期 runner 重启。
- 关键类型/函数/常量（按功能块）：
  - 入口与分流：`Args`（L22）、`EntryCommand` 枚举（L75，含 `Removed(&'static str)`）、`entry_command()`（L91）、`removed_command()`（L62，fix/task/jobs/cron/prefs/agent 已移除并给替代话术）、`run()`（L110，先查 `security::perm::in_task_process()` 拒绝任务进程拉 TUI）、`executor_entry()`（L223）、`version_text()`（L247）。
  - 常量：`DEFAULT_CLIENT_HOST: &str = "127.0.0.1"`（L43）、`DEFAULT_HUB_BIND_HOST: &str = "0.0.0.0"`（L44）、`HUB_OUTPUT_LOG: &str = "hub.stdout.log"`（L995）、`HUB_START_TIMEOUT: Duration = 30s`（L996）、`HUB_START_POLL_INTERVAL: Duration = 50ms`（L997）、`SIGTERM: i32 = 15`（L1114）、`SIGKILL: i32 = 9`（L1115）、`ACTIVE_JOB_WINDOW_MS: u64 = 6*60*60*1000`（1210 小时，L1210）、`LOOPBACK_HUB_DETECT_TIMEOUT: Duration = 200ms`（L1370）、`REMOTE_HUB_DETECT_TIMEOUT: Duration = 3000ms`（L1371）；默认端口 `port: 8787`、`http_port: 0` 在 `parse_args_from`（L655–656）。
  - 参数与数据目录：`parse_args_from()`（L649，serve/runner 互斥、--token-file 仅 serve/runner、--service 仅 runner 且不收临时连接参数）、`client_args_with_preferred_hub()`（L578，send/result 注入偏好 host/port/token）、`normalized_token()`（L773）、`auto_local_loopback_token()`（L780，回环且无显式口令时先 `config::hub_token` 再 `{data}/token`）、`read_trimmed_token_file()`（L803）、`data_dir()`（L947，优先级 `--data` > `RUMI_DATA` > `$HOME/.rumi` > `data`）、`print_help()`（L821）。
  - hub 拉起与元数据：`ensure_hub()`（L964，回环才自动拉起，任务进程拒绝）、`auto_spawned_hub_launch()`（L983）、`wait_for_hub_ready()`（L1003）、`start_and_wait()`（L1022）、`HubMeta`（L1143，pid/exe/build/launch）、`HubLaunch`（L1152）、`hub_meta_path()`（L1162，`{data}/hub.json`）、`write_hub_meta()`（L1166，tmp+rename 原子写）、`read_hub_meta()`（L1177）、`publish_hub_meta()`（L1188）、`remove_own_hub_meta()`（L1182）、`build_stamp()`（L1118，mtime 毫秒+文件大小）、`exe_build()`（L1122）、`hub_is_old()`（L1135，同 exe 不同 build 才算旧）、`note_stale_hub()`（L1233）与 `HUB_NOTE`/`take_hub_note()`（L1202/L1205，旧 hub 只提示不自动重启）。
  - hub 重启与运行任务判定：`reload_hub_force()`（L1252）→ `reload_hub_ex()`（L1261，18787 受保护、仅回环、须有官方 launch 配置且端口相符）、`stop_hub()`（L1305，SIGTERM 等 3s 再 SIGKILL 等 1s）、`wait_port_free()`（L1314）、`signal_pid()`（L1327，排除 pid≤1 和自己）、`job_is_running()`（L1212，phase 为 inflight/thinking/streaming/pulse/note 且 6 小时内更新）、`active_running_jobs()`（L1219，查 ledger）、`wait_serve_stop()`（L1349，Ctrl-C/SIGTERM，退出前 sleep 400ms 收尾）。
  - runner 重启：`split_command_tokens()`（L337）、`command_option()`（L366）、`process_runner_restart_plan()`（L390）、`wait_runner_lock_free/taken()`（L426/L447，`runner.lock` 文件锁，50ms 轮询）、`spawn_runner()`（L468，setsid 脱离）、`restart_outdated_runners()`（L502，核对 started_at 防 PID 替换，SIGTERM 后等锁 6s、新进程接管锁 2s）、`restart_self()`（L558，unix 用 exec）。
  - update：`UpdateArgs`/`parse_update_args()`（L256/L261，仅 --restart 与 --help）、`update_entry()`（L542，委托 `crate::update::run_with_options`）。
  - 连接探测与 spawn：`is_loopback()`（L1366，127.0.0.1/localhost/::1）、`can_connect()`（L1381）、`spawn_serve()`（L1393）、`serve_command()`（L1404，口令写 `{data}/hub.token` 0600，经 `--token-file` 传递不进 argv；stdout/stderr 共用 `log/service/hub.stdout.log`；setsid）。
  - 测试：`parse_update_args_tests`（L288 起）、`hub_start_tests`（L1060 起）。
- 上下游：依赖 `crate::client::tui`/`client::runner`/`client::device`（偏好与进程表）、`crate::hub::start_hub`、`crate::update`、`crate::ledger`、`crate::config`、`crate::security::perm`、`crate::presentation::links::install`（启动时装执行器链接规则）、`crate::executor::load_link_resolver`、`rumi_core::protocol`；被 `src/lib.rs`（run 入口）、`client/tui/mod.rs`（ensure_hub/reload/take_hub_note/active_running_jobs）、`client/send.rs`、`update.rs`（restart_outdated_runners）、`security/perm.rs`（entry_command/data_dir/is_loopback 复用分类）、`repo_policy.rs`、`notify.rs` 等使用。

### `src/cli/config.rs`（420 行）
- 读取深度：全文读取（1–420 行）。
- 职责：`rumi config show|migrate` 子命令。show 打印四个配置节与三个密钥各自由哪份文件生效；migrate 把 `prefer-hub.json`/`notify.json` 整份并入 `rumi.config.json`，`llm.json` 中 rumi 自身参数并入 `runtime` 节（LLM 连接参数留原地），三个旧密钥文件值复制进 `rumi.key`（0600），旧密钥文件原地保留。
- 关键类型/函数/常量：`USAGE`（L22）、`moved_files()`（L36，SECTIONS 中除 RUNTIME 外有旧文件的节）、`entry()`（L44，返回进程退出码 0/1/2）、`migrate()`（L107，目标已存在拒绝除非 `--force`；先经 `backups::Batch(Kind::ConfigMigration)` 备份到 `log/backups/config-migrate/` 再改文件，备份失败不动原配置；force 时连被替换的新文件也备份）、`read_optional()`（L250）、`pretty()`（L258）、`write_private()`（L265，临时文件 create_new + rename，private 时 unix mode 0600）。测试（L300 起）覆盖迁移、拒绝覆盖、force 备份权限（批目录 0700、密钥 0600）、备份不可用保原文件。
- 上下游：依赖 `crate::config`（config_path/key_path/describe_sources/SECTIONS/RUNTIME/RUNTIME_FIELDS/KEY_SOURCES/read_legacy_key）、`crate::backups`、`crate::cli::data_dir`、`rumi_core::protocol::nid`；被 `cli/mod.rs` 的 `Config` 分流调用；`security/perm.rs` 硬拒任务进程调用 `rumi config`（--help 除外）。

### `src/cli/device.rs`（321 行）
- 读取深度：全文读取（1–321 行）。
- 职责：`rumi device` 子命令：sync（读 `tailscale status --json` 把设备名写入 linked-devices.json，保留 roles）、list、status（Hub 汇总源码/release/进程）、tunnel-connect/tunnel-status（委托 hub_tunnel）、role set/add/remove（设备通用职能标签）。
- 关键类型/函数/常量：`entry()`（L9，手写 argv 解析；端口参数校验 1–65535 且仅 tunnel-connect 可用）、`sync_tailscale()`（L265）、`run_status()`（L271，外部命令 `tailscale status --json`，stderr 截 2000 字节）、`labels_from_status()`（L289，Self+Peer 收集进 BTreeSet 去重排序）、`collect_label()`（L305）、`node_label()`（L311，HostName 优先，否则 DNSName 首段，经 `normalize_device` 归一）。无本地数值常量（2000 为 `clip_output` 实参，L277）。
- 上下游：依赖 `crate::client::device`（linked_devices_path/load/save/roles/normalize）、`crate::device_rpc::device_status`、`crate::hub_tunnel`、`crate::process_util::clip_output`、`crate::cli::data_dir`；被 `cli/mod.rs` 的 `Device` 分流调用。

### `src/cli/service.rs`（567 行）
- 读取深度：全文读取（1–567 行）。
- 职责：`rumi service install|uninstall|status [hub|runner]`，仅 macOS：生成用户级 LaunchAgent plist 并用 launchctl bootout/bootstrap/kickstart 安装 hub 或 runner 守护；hub 带 KeepAlive，runner 不带（断线重连由进程内负责，launchd 只管开机拉起）。
- 关键类型/函数/常量：`HUB_LABEL: &str = "org.rumi.hub"`（L7）、`RUNNER_LABEL: &str = "org.rumi.runner"`（L8）、`Action`/`Target` 枚举（L11/L18）、`ServiceArgs`（L47，默认 port 8787、http_port 0）、`ServiceSpec`（L65）、`entry()`（L71）、`parse_args()`（L105，install hub 未显式 --host 时改 0.0.0.0）、`install()`（L204）、`uninstall()`（L233）、`status()`（L249）、`build_spec()`（L272，hub 走 `--token-file`；runner 先读 prefer-hub 再 `runner::login` 拿名字）、`resolve_token_file_for_hub/runner()`（L368/L383，回落 `{data}/hub.token`、`{data}/runner.token`）、`write_secret_file()`（L401，tmp+rename，0600）、`plist_xml()`（L432，XML 转义、注入 HOME/PATH、日志 `{data}/{hub|runner}.stdout.log`/`.stderr.log`）、`launch_agent_plist_path()`（L480，`~/Library/LaunchAgents/{label}.plist`）、`launchd_domain()`（L488，`gui/{uid}`）、`launchctl_list()`/`parse_launchctl_pid()`/`launchctl()`（L503/L515/L533，stderr 截 2000）、`clip_utf8()`（L545）、`ensure_macos()`（L557）。
- 上下游：依赖 `crate::client::runner::login`、`crate::client::ClientOpts`、`crate::client::device::load_preferred_hub`、`crate::cli::{data_dir, DEFAULT_CLIENT_HOST, DEFAULT_HUB_BIND_HOST}`；被 `cli/mod.rs` 的 `Service` 分流调用；`HUB_LABEL` 被 `security/perm.rs::touches_local_hub_restart` 用于硬拒触碰 hub 守护的命令。

### `src/cli/room_result.rs`（74 行）
- 读取深度：全文读取（1–74 行）。
- 职责：`rumi result <id>`：静默连接 hub，用 `ClientMsg::RoomResult` 按 offset 分页拉取房间长回复全文写到 stdout；防续读位置不前进的死循环。
- 关键类型/函数/常量：`entry()`（L7，唯一函数；默认 host 127.0.0.1、port 8787；连接与每页请求均 10s 超时（`Duration::from_secs(10)`，L37、L43）；`next_offset` 未前进报错，`None` 结束）。
- 上下游：依赖 `rumi_core::client::Client`（connect_silent）与 `rumi_core::protocol::{ClientMsg, ServerMsg}`；被 `cli/mod.rs` 的 `Result` 分流调用；host/port/token 由 `client_args_with_preferred_hub` 预先注入偏好。

### `src/cli/channel/mod.rs`（66 行）
- 读取深度：全文读取（1–66 行）。
- 职责：`rumi channel <cron|reach>` 人工通道维护入口：从 stdin 读一个 JSON 对象（TTY 直接拒绝），cron 转 `cron::call`，reach 转 `crate::reach` 查可达性。模型与任务执行进程被 `security/perm.rs` 硬拒调用此入口（模型侧走 `rumi_reach` 工具）。
- 关键类型/函数/常量：`HELP`（L7，列出 cron 的 list/show/create/update/run/dry/pause/resume/delete/builtin 与归档 clean_* 动作）、`entry()`（L14，仅接受 `[channel]` 或 `[channel, --data, dir]`）、`reach()`（L48，`deny_unknown_fields` 的 Args{target}；无 target 转 `crate::reach::list`，有 target 转 `crate::reach::probe`；hub→ssh 回落策略已收进 `src/reach.rs`，本文件不再自持路由）。
- 上下游：依赖 `crate::reach`、`super::data_dir`、`crate::set_data`；被 `cli/mod.rs` 的 `Channel` 分流调用；`perm.rs::command_denial` 对 `rumi channel` 一律拒绝（人工专用）。

### `src/cli/channel/cron.rs`（262 行）
- 读取深度：全文读取（1–262 行）。
- 职责：channel cron 的实现：定时定义的 CRUD/控制走 hub RPC（`CronSave`/`CronControl`），本地只读 `log/` 下的定义做 list/show/patch 预演；另承担归档维护四步 clean_plan/clean_archive/clean_verify/clean_remove（先校验、hub 逐卡删除成功后才移除源文件）。
- 关键类型/函数/常量：`WAIT: Duration = 10s`（L14）、`Action` 枚举 14 种（L17）与 `Action::parse`（L35）、`Args`（L58，`deny_unknown_fields`：action/id/from/date/name/def/patch）、`call()`（L74：create/update 补 from（缺省取 def.created_by.from），update 用 `edit::update_def` 本地预演再 `with_update_receipt`；builtin 仅 `daily-archive` 模板（`ledger::archive_clean::builtin`）；clean_archive 默认日期取 `Asia/Shanghai`；clean_remove 先 `verify` 再逐卡 `TaskControl::Delete`，失败即停）、`require_id()`（L226）、`archive_root()`（L230，`{data}/log/archive/{date}`，日期仅允许数字和 `-`）、`request()`（L241，`rpc_target` + `connect_silent`，等 `ServerMsg::Ok` 登录后发消息，收 `Sys` 作为回执；旧 hub 不认 cron 消息时报需升级）。
- 上下游：依赖 `rumi_core::client/protocol`（CronAction/TaskAction）、`crate::integrations::cron::{self, edit}`、`crate::ledger::archive_clean`、`crate::client::device::rpc_target`、`crate::data_dir_or_default`；被 `channel/mod.rs` 调用。

### `src/presentation/mod.rs`（10 行）
- 读取深度：全文读取（1–10 行）。
- 职责：呈现层门面：声明 glossary/links/markdown/reply/table 五个子模块，re-export `final_text`/`split_reasoning`/`trim_owned`/`REPLY_STYLE`/`TableIntent`；定位是「共享回复呈现：输出约定与文本语义，不含 UI 状态」。
- 关键类型/函数/常量：`pub(crate) use reply::{final_text, split_reasoning, trim_owned, REPLY_STYLE}`（L9）、`pub(crate) use table::TableIntent`（L10）；glossary/links/markdown 为 pub(crate) 模块，reply/table 私有仅经 re-export。
- 上下游：被 `src/agent/`（llm/rig_loop/rig_hook）、`src/prompts/system.rs`、`src/client/tui/` 各视图、`src/cli/mod.rs`（links::install）使用。

### `src/presentation/glossary.rs`（467 行）
- 读取深度：全文读取（1–410 行）。
- 职责：词条（字典）语义：从 `R-*.md` 笔记（frontmatter `entry: true`）与 Markdown 表格解析 `DictEntry`；提供大小写不敏感、ASCII 词边界约束的最长匹配索引 `GlossaryIndex`，以及 `【词条】`/`#词条` 标记识别，供 TUI 弹窗与补全使用。
- 关键类型/函数/常量：`ENTRY_PREFIX: &str = "R-"`（L9）、`ENTRY_EXT: &str = ".md"`（L10）、`DEFINITION_MAX_CHARS: usize = 48`（L54，定义/hint 截断上限，超出末位换省略号）；`DictEntry`（L13，term/definition/source/registered/link）、`entry_from_note()`（L23，定义优先 frontmatter `summary:` 第一分句，来源标「规则摘要」）、`summary_definition()`（L57，按 `；;。` 切首句）、`clamp_chars()`（L71）、`note_hint()`（L81，`#` 补全 hint）、`term_from_path()`（L100）、`note_body_parts()`（L108，正文首句为定义，`来源：X · 日期` 行给来源/登记日）、`parse_entries()`（L137，Markdown 表格，表头须含 词条/term/术语）、`strip_term_brackets()`（L231）、ASCII 边界 `ascii_word_cont/lead/trail`（L246–256，`rumi` 不命中 `rumi_task`，句读不算词）、`eq_ignore_case`/`starts_with_ignore_case`（L258/L264）、`marked_term_at()`（L277，`【…】`）、`hash_term_start()`（L288，排除行首 ATX 标题）、`GlossaryIndex`（L308：按 term 字符数降序排序去重、首字符折叠分桶 `by_first`、`fingerprint` 用 DefaultHasher；`match_at()` L354 最长优先匹配）。测试（L376 起）覆盖最长匹配、Unicode 大小写折叠（İş/K）与边界。
- 上下游：依赖 `super::links::{parse_link, DictLink}`、`crate::agent::rule_notes::split_frontmatter`；被 `client/tui/dictionary.rs`、`client/tui/input.rs`、`client/tui/transcript.rs` 等使用。

### `src/presentation/links.rs`（606 行）
- 读取深度：全文读取（1–573 行）。
- 职责：链接语义中枢：内置识别 `rumi-note:`/`rumi-task:`/裸 URL/任务号/笔记名，叠加执行器注入的 `LinkResolver` 规则（prefix/regex → URL 模板）；规则产物受 scheme 白名单约束，执行器规则优先于内置解析，同文本命中多条时最晚声明者胜。
- 关键类型/函数/常量：`ALLOWED_SCHEMES: [&str; 5] = ["http", "https", "rumi-note", "rumi-task", "aide"]`（L135）；`LinkKind`（L7，Url/Note/Task/External/Cmd/ExecutorActionConfirm/Other）、`DictLink`（L30）、`LinkRule`（L37，serde `match`+pattern+url_template）、`MatchKind`（L46，Prefix/Regex）、`CompiledRule`（L51，bare/exact 两条锚定正则）、`LinkResolver`（L58）与全局 `RESOLVER: OnceLock`（L60）、`install()`（L62，cli 启动时调用一次）、`add()`（L67，模板必须以白名单 scheme 开头，http/https/aide 须 `scheme://`，模式不得匹配空文本）、`resolve()`（L99，`rev()` 后声明优先；捕获组 expand 进模板）、`dest()`/`rule_at()`（L113/L120）、`link_from_rule_url()`（L144，产物禁控制字符/空白；http(s)/aide 经 `url::Url` 校验 host 非空且无用户名密码）、`dict_link_from_frontmatter()`（L177，只认 note/task/url）、`parse_link()`（L194，`kind:target`，可带 `link:` 前缀）、`dict_link_from_dest()`（L219，Markdown 目的地入口）、`builtin_dest()`（L230，`%20` 还原空格）、`task_id_at()`（L264，首段 ≥6 位小写 hex 且含字母 + `-` + 1–6 位 hex，两侧非词字符，`2026-12-04` 不误认）、`note_name_at()`（L309，前缀 `R-/P-/A-/Archive-`，可带 `.md`）、`url_at()`（L334，到空白/非 ASCII 止，剪尾部标点 `.,;:!?)]}`）、`bare_link_at()`/`rule_link_at()`/`rule_code_link()`/`builtin_bare_at()`（L369–398）。测试（L401 起）覆盖规则优先、scheme 负对照（javascript:/data:/file: 等一律不产链接）、`SES_(\d+)` → `aide://session/$1` 运行时规则、后声明覆盖。
- 上下游：依赖 `regex`、`url`、`serde`；`install` 由 `cli/mod.rs` 用 `crate::executor::load_link_resolver` 注入；被 `client/tui/`（notes/tasks/transcript/markdown/input/state）、`agent/llm.rs`、`agent/rig_rmcp.rs`、`executor.rs`、`glossary.rs` 使用。

### `src/presentation/markdown.rs`（254 行）
- 读取深度：全文读取（1–254 行）。
- 职责：显示用 Markdown 预处理：把 AVG 式双链 `[[笔记名]]` 归一成 `[名](<rumi-note:名>)` 再交 pulldown-cmark 解析（启用 TABLES/STRIKETHROUGH/TASKLISTS，TextMergeStream 合并文本事件）；围栏代码块内原样保留。
- 关键类型/函数/常量：`DisplayMarkdown<'a>(Cow<'a, str>)`（L5）、`new()`（L8）、`events()`（L12）、`normalize_note_links()`（L22，```/~~~ 围栏开关；名字为空或含 `[]\n\r` 不当链接；尖括号包住目标防空格截断）、`strip_emoji`（TUI 与详情渲染共用的 emoji 过滤）、`short_url_label`（长 URL 缩短显示）、`heading_matches_note_name`（标题是否命中笔记名）。测试（L66 起）验证双链解析与围栏内字面保留。
- 上下游：依赖 `pulldown_cmark`；被 `client/tui/markdown.rs`、`presentation/table.rs`（测试）等渲染路径使用；产物链接经 `links::dict_link_from_dest` 分类。

### `src/presentation/reply.rs`（81 行）
- 读取深度：全文读取（1–86 行）。
- 职责：回复口径与 `<think>` 块剥离：`REPLY_STYLE` 是注入提示词的中文输出约定（先结论、短答一段、少标题表格、代码用反引号/围栏、常规答复不超 300 字；提到任务卡不写裸卡号，一律用 `[卡标题](rumi-task:<卡号>)` Markdown 链接、链接文字用标题）；`final_text` 去掉成对 think 块（未闭合保留），`split_reasoning` 把 think 内容拆成 reasoning 列表（未闭合也收进）。
- 关键类型/函数/常量：`REPLY_STYLE: &str`（L1）、`final_text()`（L8）、`split_reasoning()`（L12）、`trim_owned()`（L26，原地截断复用缓冲，测试断言指针不变）、`remove_think_blocks()`（L59，`keep_unclosed` 区分两种口径）。测试（L35 起）覆盖缓冲复用与未闭合块行为。
- 上下游：经 `presentation/mod.rs` re-export；被 `agent/llm.rs`、`agent/rig_loop.rs`、`agent/rig_hook.rs`、`prompts/system.rs`（REPLY_STYLE 进系统提示）使用。

### `src/presentation/table.rs`（184 行）
- 读取深度：全文读取（1–184 行）。
- 职责：把工具返回的结构化 JSON 按 `TableIntent`（rows 路径 + 标题 + 列映射）渲染成 Markdown 表格：字节预算内逐字写入，单元格字面转义（控制字符换空格、ASCII 标点加 `\`），超预算或列全不匹配返回 None 走原始文本回落。
- 关键类型/函数/常量：`TableIntent`（L7，Deserialize：rows/title/columns）、`Column`（L14，key/label）、`markdown()`（L20，列数限 `(1..=8)`（L26）；可复用已解析的 `unchanged_structure`）、`render()`（L36，标题行含 page/total 分页信息；空 rows 输出「本页没有记录。」；String/Bool/Number 可显示，Null/缺失显 `—`，其他类型整体放弃；structure 路径的 f64 走 JSON round trip 保持与文本路径一致）、`TableOutput`（L96，实现 `fmt::Write`，`write_str`/`literal` 按 `limit` 字节硬截，L101/L112）。测试（L129 起）验证单元格不被当 markup、转义后字节计数与 fallback。
- 上下游：依赖 `serde`/`serde_json`；经 `presentation/mod.rs` re-export `TableIntent`；被 `agent/rig_rmcp.rs`、`agent/llm.rs` 等工具结果呈现路径使用。

### `src/security/mod.rs`（2 行）
- 读取深度：全文读取（1–2 行）。
- 职责：安全模块门面，仅声明 `pub(crate) mod log_redaction;`（L1）与 `pub(crate) mod perm;`（L2）。
- 关键类型/函数/常量：无。
- 上下游：被 `crate::security::perm` / `crate::security::log_redaction` 路径的所有调用方间接使用（agent、hub、cli、executor）。

### `src/security/log_redaction.rs`（253 行）
- 读取深度：全文读取（1–253 行）。
- 职责：日志脱敏，两档口径：Gateway（LLM 网关日志）与 Tool（工具回执）。按行处理：敏感头整值替换 `[REDACTED]`，键值/前缀型密钥截到各自边界；Tool 档额外把 URL 整体替换 `[url]` 并多认 `magic_link=`、`x-auth-secret:`、`token:`。无改动时返回 `Cow::Borrowed` 零拷贝。
- 关键类型/函数/常量：`HEADERS`（L3，authorization:/proxy-authorization:/cookie:/set-cookie:/x-api-key:/api-key:/x-rumi-token: 共 7 项）、`KEYS`（L12，api_key=/apikey=/token=/password=/secret= 共 5 项）、`PREFIXES`（L13，Bearer /bearer /sk-/ghp_/github_pat_/xoxb-/xoxp- 共 7 项）、`LogKind`（L24）；`gateway_log()`（L29）、`tool_log()`（L33）、`tool_log_owned()`（L37，无改动复用原 String，测试断言指针）、`tool_log_view()`（L44）、`redact()`（L48，逐行）、`redact_line()`（L62）、边界函数 `gateway_key_end`/`gateway_prefix_end`/`tool_prefix_end`（L117/L121/L125，gateway 的 sk- 值可含 `/`，tool 的到 `/` 即止等差异）、`redact_value()`（L129，循环替换全部出现）、`redact_urls()`（L154，http/https/ws/wss 大小写不敏感）。测试（L191 起）覆盖两档边界差异、借用零拷贝、CRLF 归一。
- 上下游：无 crate 内依赖（纯 std）；被 `agent/llm.rs`（gateway_log）、`agent/rig_hook.rs`、`agent/rig_rmcp.rs`、`hub/dispatch/mention.rs`（tool_log*）使用。

### `src/security/perm.rs`（2258 行）
- 读取深度：全文读取。
- 职责：工具权限判定中心。执行端每次工具调用（`permission.request`/`permission.requested`）由 `reply()` 决定放行/拒绝：先过硬拒黑名单（shell 命令解析），再按 lane（Task/Session）的 allow 名单 glob 匹配，再按 lane 的 `reach` 主机/命令白名单核对 `rumi_reach` 参数（`reply()` 与 `tools::invoke` 两个入口共用 `ReachRules::denial`），最后按 lane 的 `shell` 命令前缀规则核对每个子命令。白名单只读 `{data}/rumi.config.json` 的 `permissions` 节；无配置时任务 AllowAll、会话用安全默认名单；配置写坏（含节顶层旧 `shell` 字段）一律 Broken 全拒。另提供任务进程标识与 CLI 拒绝、MCP 服务器门、读路径额外根目录。
- 关键类型/函数/常量（按功能块）：
  - 常量与任务标识：`TOOL_ROOTS_SECTION`（L12，取 `config::TOOL_ROOTS.0`）、`TASK_ENV: &str = "RUMI_TASK_EXECUTION"`（L13）、`REACH_TOOL: &str = "rumi_reach"`（L15）、`MAX_RULES: usize = 64`（L28）、`MAX_RULE_CHARS: usize = 128`（L29）、`MAX_STARS: usize = 8`（L30）、shell 嵌套深度上限 `depth > 8`（L553、L1302）、请求对象递归深度上限 `depth > 3`（L1428）。
  - lane 与策略：`in_task_process()`（L17）、`task_cli_denial()`（L21）、`Lane{Task,Session}`（L34）与 `for_turn()`（L40，chat/foreground 为 Session，其余为 Task）、`PermissionPolicy` trait（L58，含默认不拦的 `reach_denial(args)`）、`ReachRules{hosts,commands}`（L74；`denial()` 在 L1180）、`Policy{AllowAll,AllowList{patterns,shell,reach},Broken}`（L81；`allow()` 在 `shell` 规则非空时放行 shell/bash 名字；`reach_denial()` 仅 `Some(rules)` 时生效）、`default_for_lane()`（L213，Session 默认 `["rumi_task","rumi_executor","rumi_cron","rumi_skill","rumi_reach"]` 且 `reach: Some(默认空规则)`，只能 list）、`describe()`（L234，附 shell 规则与 reach 白名单）、`load()`（L265，只读 `config::section(PERMISSIONS)`）、`coding_tool_extra_roots()`（L277，`tool_roots` 节写坏只忽略该项不影响权限）。
  - MCP 门：`explicitly_allows_mcp_server()`（L142，服务器须字面点名或非空前缀+`*`；`mcp`/`mcp/*`/`mcp/**` 不开门）、`allows_mcp_tool()`（L175）、`may_allow_mcp_server()`（L183，目录查询前的粗筛）、`explicitly_allows()`（L130）。
  - 配置解析：`section_policy()`（L318）、`resolve_lane_policy()`（L331，lane 节只认 allow 数组与可选 shell、reach；未知字段 Broken；缺 lane 节回落共享 allow，两者皆无 Broken）、`lane_reach_default()`（L399，会话 lane 没写 reach 时补空规则）、`parse_reach_rules()`/`parse_reach_list()`（L415/L436，`{"hosts":[...],"commands":[...]}`；hosts 不收 `*`，沿用 64/128/8 上限，写坏 fail-closed）、`parse_shell_rules()`（L468，命令前缀字符串数组，沿用 64/128/8 上限）、`parse_value()`（L1103，`{"allow":[...]}` 或裸数组）、`obsolete_shell_policy()`（L1133，节顶层旧 shell 字段 fail-closed 给迁移指引）、`parse_allow()`/`parse_allow_with()`（L1139/L1143）。
  - reach 判定：`ReachRules::denial()`（L1180，`ssh` 先查主机再查命令、`probe` 只查主机、`list`/`assign` 不拦）、`reach_host()`（L1265，去 `user@`、小写、去尾点与 `.local`）、`reach_rule_matches()`（L1275，逐 token `*` 通配且必须整条命中＝token 数相等，不允许多余参数）、`reach_arguments()`（L1402，从权限请求抽 `rumi_reach` 的 arguments）。
  - 判定与硬拒：`Reply{result,denial}`（L497，approve-once/reject JSON）、`reply()`（L504）、`hard_denial()`（L543）、`shell_denial()`（L552，引号/转义不完整拒绝；sh/bash/zsh/dash/ksh 的 `-c` 脚本递归核对）、`command_denial()`（L581，rumi channel/config/executor/notify 人工专用（--help 除外）；禁拉 TUI；禁 hub 重启类；pkill/killall 拒绝；kill 仅确定性单 PID 且核对非本地 hub）、`shell_rule_denial()`（L1292）、`command_rule_denial()`（L1301，lane `shell` 规则非空时逐子命令核对，`sh -c` 递归 ≤8 层，拒绝语带允许规则）、`rule_matches()`（L1337，按空白切 token 前缀匹配，首 token 比命令名，逐 token `*` 通配）、`kill_targets()`（L645，拒 pid 0/进程组/非数字）、`launches_rumi_tui()`（L727）、`touches_local_hub_restart()`（L771，kill*+rumi、HUB_LABEL、__reload-hub、/reload、/restart、update、service 非 status、serve）、`first_rumi_subcommand()`（L814，跳过带值选项）、`rumi_option_takes_value()`（L840）、`rumi_help_flag()`（L855）、`unwrapped_command()`（L871，剥 env/command/exec/nohup/VAR= 前缀）、`shell_tokens()`（L884，按 `;&|()` 与空白切分多命令；识别 heredoc：`<<[-] ['"]定界符['"]` 的正文是数据不按 shell 引号分词，未终止拒；未引号定界符正文里的 `$(…)`/反引号命令替换片段仍递归过硬约束）、`substitution_fragments()`（L1025）。
  - 请求抽取与匹配：`inspect()`（L1359，toolName/tool/mcpToolName/serverName/kind → 键集合）、`custom_tool_name()`（L1414）、`request_objects()`/`collect_objects()`（L1395/L1427，沿 permissionRequest/request/data/params 下钻 ≤3 层）、`expand()`（L1449，别名互认 shell/bash、write/edit、read/view、url、mcp、custom-tool、hook）、`listed()`/`normalize()`（L1485/L1492，trim+小写）、`glob_match()`（L1496，递归 `*` 通配）。
  - 测试（L1532 起）：permissions 节权威、lane 覆盖不互通、MCP 点名/前缀通配边界、tool_roots 只认合并配置、CLI 与 shell 硬拒共用分类、会话 lane 无 `shell` 规则时不做子白名单、lane `shell` 规则开放并收口命令（含串联/替换/`sh -c`/写坏 fail-closed）、节顶层旧 shell 配置 fail-closed、`reach` 主机与命令白名单（含 heredoc 参数、尾部加参数翻写操作、未引号 heredoc 替换、权限请求与工具调用同判）与写坏 reach 配置 fail-closed。
- 上下游：依赖 `crate::config`（section/PERMISSIONS/TOOL_ROOTS/CONFIG_FILE）、`crate::cli::{entry_command, EntryCommand, data_dir, service::HUB_LABEL}`、`crate::client::device::collect_runtime_processes`、`serde_json`；被 `agent/llm.rs`、`agent/rig_loop.rs`、`agent/rig_rmcp.rs`、`agent/tools/*`、`executor.rs`、`executor/process.rs`、`hub/jobs.rs`、`hub/presence.rs`、`hub/dispatch/mention.rs`、`cli/mod.rs` 使用。

## 本组要点 · 07a（供主文档）

- **数据目录解析**：`cli::data_dir()`（cli/mod.rs L947）优先级 `--data` 参数 > `RUMI_DATA` 环境变量 > `$HOME/.rumi` > 相对 `data`；各子命令统一走它，内部默认目录复用 `data_dir_or_default()`（channel/cron.rs 使用）。
- **连接回落链（CLI 侧）**：客户端默认 `127.0.0.1:8787`（L43、L655），serve 默认监听 `0.0.0.0`（L44）；未显式 `--host` 时读 prefer-hub（经 `client::device::load_preferred_hub`），显式 host 则禁用自动拉 hub；回环无口令时按 `rumi.key.hub_token` → `{data}/token` 取（L780）；send/result 由 `client_args_with_preferred_hub`（L578）预注入偏好。hub 自动拉起限时 30s、50ms 轮询（L996–997），探活回环 200ms/远端 3s（L1370–1371）；`{data}/hub.json` 记录 pid/exe/build/launch，`/reload` 须官方 launch 配置且端口相符，18787 hub 受保护；「运行中任务」只认 6 小时窗口内的 inflight/thinking/streaming/pulse/note（L1210）。
- **配置备份迁移**：`rumi config migrate`（cli/config.rs）把 prefer-hub.json/notify.json 整份、llm.json 的 rumi 自身字段（runtime 节）并入 `rumi.config.json`，密钥复制进 `rumi.key`（0600），旧密钥文件原地保留；改前按批备份到 `log/backups/config-migrate/`（批目录 0700），备份失败不动原文件；目标已存在须 `--force`，被替换目标同样先备份。所有私密写入走 tmp create_new + rename。
- **服务安装**：`rumi service`（cli/service.rs）仅 macOS，写 `~/Library/LaunchAgents/org.rumi.{hub,runner}.plist`，launchctl `bootout→bootstrap→kickstart -k`（域 `gui/{uid}`）；hub 带 KeepAlive、runner 不带；口令一律经 `--token-file`（`{data}/hub.token`/`runner.token`，0600）不进 argv；runner 安装前先 `runner::login` 固定名字并沿用 prefer-hub。
- **词条/链接解析与回复口径**：词条只认 frontmatter `entry: true` 的 `R-*.md`，定义取 `summary:` 首分句、48 字符截断（glossary.rs L54）；链接 scheme 白名单固定 5 种 `http/https/rumi-note/rumi-task/aide`（links.rs L135），执行器规则经 `OnceLock` 全局安装（cli 启动时 `links::install(executor::load_link_resolver)`），后声明优先、产物再校验（禁控制字符/凭据）；任务号形态 ≥6 位 hex 含字母 + `-` + 1–6 位 hex。回复口径 `REPLY_STYLE`（reply.rs L1）注入系统提示；`<think>` 剥离分「最终回复保留未闭合」与「日志全收」两口径；表格渲染列数 1–8、字节预算硬限、单元格字面转义防注入（table.rs）。
- **工具权限与日志脱敏**：权限只读 `rumi.config.json.permissions`，lane 分档（Session 默认 rumi_task/rumi_executor/rumi_cron/rumi_skill/rumi_reach，不含 read/search；Task 默认 AllowAll），坏配置/节顶层旧 shell 字段 fail-closed 全拒；名单上限 64 条/单条 128 字符/8 个 `*`（perm.rs L28–30）；lane 可另配 `shell` 命令前缀规则（`permissions.session.shell: ["dws"]`），非空即授权 shell 工具但每次执行逐子命令核对，规则严于 allow 里的裸 shell；lane 的 `reach` 白名单（`permissions.session.reach: {hosts,commands}`）把 `rumi_reach` 的 probe/ssh 收在固定主机与只读远端命令内：主机逐字比对（不收 `*`），命令必须整条命中（token 数相等，不允许多余参数），会话 lane 没配时只能列名册，权限请求与 `tools::invoke` 同判；硬拒黑名单先于名单与规则：人工专用子命令（channel/config/executor/notify）、拉 TUI、hub 重启类、pkill/killall、kill 非确定 PID 或命中本地 hub；shell `-c` 递归 ≤8 层、请求下钻 ≤3 层；任务进程以 `RUMI_TASK_EXECUTION` 环境变量标识（L13）。MCP 服务器须点名（或前缀通配），`mcp/**` 不开门。日志脱敏两档：Gateway 与 Tool 共享 7 敏感头/5 键/7 前缀（log_redaction.rs L3–21），Tool 档额外 URL→`[url]`、magic_link= 等，边界函数分档；无改动零拷贝借用。
