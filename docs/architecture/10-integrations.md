# 10 · 集成层（cron 定义与 tailscale）

本册覆盖 `src/integrations/` 全部 6 个文件：cron 定义/表达式/编辑/进度与 tailscale 探测。cron 定义留在集成层，到点交 Hub 调度普通任务。
集成层只放「外部世界的接入与数据」：cron 子模块负责定时任务定义、表达式解析、建改校验与 watch 运行判定，全部只加工数据，不调度、不派发——到点由 Hub（`src/hub/cron.rs`、`src/hub/scheduler.rs`）取定义并调度成普通任务卡。tailscale 子模块是 Tailscale CLI 的适配器，负责设备发现（Peer 快照）、目标解析与 SSH 连通探测，供 Hub 隧道与 TUI 设备页使用。`mod.rs` 仅做模块声明，两个子模块互不依赖。

### `src/integrations/mod.rs`（2 行）
- 读取深度：全文读取（1–2 行）。
- 职责：集成层入口，仅声明 `pub(crate) mod cron;` 与 `pub(crate) mod tailscale;` 两个子模块，无任何逻辑。
- 关键类型/函数/常量：无（纯模块声明，L1–L2）。
- 上下游：被 `src/lib.rs` 挂载；下游是 `cron/` 与 `tailscale.rs`。

### `src/integrations/cron/mod.rs`（492 行）
- 读取深度：全文读取（1–479 行）。
- 职责：定时任务定义与运行记录的数据层。定义存 `log/cron/<id>.json`（写 `.{id}.json.tmp` 再 rename 原子落盘），运行记录追加 `log/cron/runs/<id>.jsonl`；字段全带 serde 默认，旧文件缺字段也能读。本模块只管数据，不调度。
- 关键类型/函数/常量：
  - 常量：`SELF_HEAL_RETIRED`（L13，self_heal 已下线的提示文案）；`CRON_ZOMBIE_REAPED = "定时运行僵尸轮已收口"`（L17，僵尸轮兜底收口的结构化 reason 前缀，由 `src/hub/cron.rs` 写入）；`RECENT_RUNS = 20`（L20，定义内只留最近 20 条运行摘要，全量在 jsonl）。
  - 定义侧类型：`Schedule`（L24，默认 expr `"0 3 * * *"`、human「每天 03:00」，L34–35）；`OnMiss`（L42，Skip/RunOnce，默认 RunOnce 只补一次）；`OnOverlap`（L51，Skip/Queue，默认 Skip）；`OnFail`（L60，默认 `notify: true`、`pause_after: 3`，L69–70，失败或受阻连续 3 轮自动暂停，0 = 不暂停）；`Decision`（L77）、`CardStep`（L85，含 `dry` 试跑标记）、`CardTemplate`（L98，执行说明含 `text` 正文原样透传卡面）、`CreatedBy`（L112）。
  - 运行侧类型：`Trigger`（L121，Schedule/Catchup/Manual/Dry）；`RunStatus`（L131，Skipped/Started/Ok/Checked/NoChange/Progress/Blocked/Failed/AwaitConfirm(仅读旧)/Stopped）；`RunStatus::observed()`（L148，Ok/Checked/NoChange/Progress/Blocked 算「有观察结果」）；`RunStatus::stalled()`（L157，Failed/Blocked 算本轮没推进，计入连续未推进；受阻同时仍算观察，输入基线照更）；`Watch`（L165，显式本地输入：task_ids、follow_latest_task、notes、output_notes、recheck_minutes）；`LessonCandidate`/`LessonVerdict`/`LessonRecheck`（L177/L186/L193，历史 self_heal 遗留字段，仅保可读）；`CronRun`（L202，run_id/due_at/fired_at/trigger/task_id/job_id/status/input_version/output_versions 等）。
  - `CronDef`（L233）：id/name/schedule/tz（默认 `"Asia/Shanghai"`，L268）/runner/card/on_miss/on_overlap/on_fail/time_budget_minutes（单轮时间预算分钟数，0 = 按节拍自动取 70%）/enabled/dry_run/next_run（ms 缓存）/last_due（跨重启去重）/fail_streak/paused_reason/`legacy_self_heal`（保留旧标记防旧门控定义变无门控）/watch/runs；任务线忙不再是字段：cron 占独立 cron 槽，到点即派（旧 `defer_when_busy` 退役，磁盘上带这个键的旧定义照旧可读、写出时丢掉）。
  - 方法：`from_input`（L296，拒收带 self_heal 的新输入）、`retired`（L303）、`round_budget_ms`（单轮时间预算：显式分钟数优先，否则按本轮节拍 70%）、`human_duration` / `timeout_reason`（收尾结论文案，写明单轮超时与已到进度）、`last`（L307）、`record`（L312，按终态维护 fail_streak 与自动暂停：stalled 累加并到 pause_after 暂停，其余 observed 清零；同 run_id 覆盖否则追加；淘汰超出 RECENT_RUNS 的旧摘要但不淘汰未结束的 Started 运行）。
  - 落盘函数：`safe_id`（L343，非空、≤128 字符、仅 ASCII 字母数字/`-`/`_`）；`dir(log)`（L352，返回 `log/cron`）；`save`（L356，tmp+rename）；`load`（L372，retired 定义强制停用并写 paused_reason）；`load_all`（L387，按 id 排序、坏文件跳过）；`append_run`（L402，追加 `log/cron/runs/<id>.jsonl`）；`load_runs`（L420）/`read_runs`（L424，同 run_id 后写为准、保持首次出现顺序）。
- 上下游：依赖 serde/serde_json 与标准库；被 `src/hub/cron.rs`（调度）、`src/hub/scheduler.rs`、`src/agent/tools/cron.rs`（rumi_cron 工具）、`src/cli/channel/cron.rs`（人工通道）、`src/ledger/archive_clean.rs`、`src/prompts/cron.rs` 使用；子模块 edit/expr/progress 在此声明（L10–12）。

### `src/integrations/cron/edit.rs`（562 行）
- 读取深度：全文读取（1–558 行）。
- 职责：定时定义的建改与读侧投影。人工通道（`rumi channel cron`）与对话工具（`rumi_cron`）共用同一套合并/校验逻辑，不开第二套；只加工定义数据，不派发、不写盘（落盘由调用方交给 Hub）。
- 关键类型/函数/常量：
  - 入口与校验：`require_id`（L11）；`parse_def`（L17，from_input + validate_def）；`validate_def`（L24，pub(crate)，供 Hub 创建期静态干跑校验复用；card.title/card.goal 要么全空走 name，要么都不能空，防空卡）。
  - 读侧投影：`list`（L42，返回 id/name/enabled/next_run/schedule 摘要）；`show`（L58，定义 + 全量 runs）；`with_update_receipt`（L65，回执补 changed 现值与「只影响下一次建卡」的 scope 语义）。
  - 合并核心：`merge_update`（L77，递归对象合并，未知字段报错）；常量 `CARD_ALIASES`（L93，5 个顶层照收的 card 字段：steps/no_go/scope_note/goal/text）、`CARD_ONLY`（L96，3 个必须写 card. 前缀的字段：title/kind/decisions）、`RUNTIME_KEYS`（L99，7 个 hub 自维护的运行期字段一律拒改：id/created_by/runs/last_due/fail_streak/paused_reason/next_run）、`SAVE_KEYS`（L110，11 个可 patch 顶层字段：name/schedule/tz/runner/on_miss/on_overlap/on_fail/time_budget_minutes/enabled/dry_run/watch）。
  - `normalize_patch`（L126，顶层别名与嵌套 card 归一，同字段两处写拒收，self_heal 拒收，`defer_when_busy` 已退役直接报错）；`inspect_card_patch`（L181，card 子键值校验 + 回执现值摘要；`acceptance` 键直接拒收（已随验收链路删除，不再可写）；text 空串合法表示清正文）；`validate_steps`（L224，pub(crate)，供 Hub 创建期静态干跑校验复用；n 从 1 起连续唯一、deps 指向存在的 n 且不许自依赖、title/target/check 不能全空）。
  - `update_def`（L274，load → retired 拒 → normalize → inspect → merge → 反序列化校验 → 回执贴改后现值；校验不过盘上不动；watch 从无到有时先铺 `Watch::default()` 再合并，`watch: null` 可整体清除）。
  - 测试（L315–558，`mod tests`）：扁平/嵌套写法等价、text 透传与旧定义缺省、步骤连续性与 deps 校验、acceptance 键拒绝（`acceptance_patch_rejected_and_empty_no_go_items_rejected` L488，已随验收链路删除）、未知/分层/运行期键拒绝、watch 增量合并与清除。
- 上下游：依赖 `super`（load/load_all/read_runs/CardStep/CronDef/Watch/SELF_HEAL_RETIRED）；被 `src/agent/tools/cron.rs`、`src/cli/channel/cron.rs`、`src/hub/cron.rs`（L854 `cron_tool_local` 起）与 `src/hub/dispatch/relay_record_tests.rs` 使用。

### `src/integrations/cron/expr.rs`（328 行）
- 读取深度：全文读取（1–328 行）。
- 职责：cron 表达式解析与下次运行计算。支持 5 段（分 时 日 月 周）`*`/`n`/`a-b`/列表/`*/n`/`a-b/n`，周 0 与 7 都是周日，日与周同时受限按标准 cron 取「或」；简写 `@yearly/@monthly/@weekly/@daily/@midnight/@hourly/@every 1h30m`；时区只支持固定偏移，不涉及夏令时。纯计算，无 IO。
- 关键类型/函数/常量：
  - 常量：`MIN_MS = 60_000`（L8）；`DAY_MIN = 1440`（L9）；`SCAN_DAYS = 366 * 30`（L11，= 10980 天，覆盖 2 月 29 日恰逢某周几的 28 年周期）；`WEEK`（L273，中文星期表）。
  - 类型：`Spec`（L14，Fields 或 Every(ms) 固定间隔）；`Fields`（L21，min/hour/dom/month/dow 位图 + dom_any/dow_any）。
  - 解析：`field`（L31，段 → 位图）；`num`（L64）；`every`（L71，s/m/h/d 单位，不足 1 分钟按 1 分钟）；`parse`（L95，简写展开 + 5 段解析，dow 位 7 归并到 0）。
  - 时区与历法：`tz_offset`（L133，UTC=0、上海/港台/新加坡等=480 分钟、东京/首尔=540，或 `±HH:MM` 且 h≤14、m<60）；`civil_from_days`（L154，Howard Hinnant  civil-from-days 算法，1970 纪元 → 年月日）。
  - 匹配与计算：`Fields::day_ok/time_ok/first_at_or_after/last_at_or_before`（L174–230，按日扫描位图匹配，1970-01-01 是周四）；`next_after`（L232，严格晚于 after_ms 的下次运行；Every 从 anchor 对齐）；`last_at_or_before`（L248）；`missed`（L262，`(last_due, now]` 内有应运行时刻则只补最近一个；last_due=0 从未触发不补）。
  - 展示：`single`（L269）；`human`（L276，「每天 03:00」「工作日 09:30」「每 2 小时」等，认不出回落原表达式）。
- 上下游：无内部依赖（纯 std）；被 `src/hub/cron.rs`（作为 cron_expr 计算 next_run/补跑）、`src/integrations/cron/mod.rs` 声明、`src/ledger/archive_clean.rs`（借 tz_offset/civil_from_days 做日期换算）使用。

### `src/integrations/cron/progress.rs`（326 行）
- 读取深度：全文读取（1–302 行）。
- 职责：watch Cron 的输入观察与运行结论收口：校验 Watch 配置、对任务卡快照与笔记内容做版本指纹（sha256）判定是否需要复查，以及对模型回报的结构化结论做证据核验（推进必须有真实交付回执）。
- 关键类型/函数/常量：
  - 观察侧：`append_report`（L12，转调 `crate::prompts::cron::append_report`）；`note_name`（L16，去 `.md` 后缀）；`validate`（L20，至少一个输入；上限 256 个任务、128 篇输入/输出笔记，L27–29；笔记名合法且不重复、任务号 `task::safe`）；`note_version`（L46，笔记内容 sha256，拒绝符号链接等非普通文件）；`watched_tasks`（L60，task_ids ∪ follow_latest_task 指向的最近一次 Progress 非 Dry 运行的卡）；`input_version`（L75，任务快照字段 + 输入笔记指纹 + card 模板整体 sha256）；`should_review`（L102，输入版本变了、或超过 recheck_minutes×60_000 ms 的全量巡检间隔才复查）；`output_versions`（L121，业务输出笔记的当前指纹，可缺省 None）。
  - 收口侧：`Kind`（L139，Checked/NoChange/Progress/Blocked）；`Report`（L148，deny_unknown_fields：kind/reason/evidence/next_step/task_id/note）；`Settlement`（L157，status/reason/task_id）；`settle`（L163，结论 ≤16_000 字节（L169）、reason/evidence ≤4000 字符非空（L173）、Progress/Blocked 必须给 next_step；Dry 试跑不许记 Progress；Progress+task_id 必须核验本轮 job 的成功建卡回执与新卡快照（created_ms ≥ fired_at、未删除），缺 task_id 时仅当本轮恰有唯一成功建卡才补全；Progress+note 必须核验笔记内容变化且存在本轮写入回执；其余组合拒绝）。
  - 测试（L240–302）：fenced JSON 结论、缺 task_id 时的唯一建卡回执补全与各种拒绝路径。
- 上下游：依赖 `crate::agent::tools::note`、`crate::ledger::task`（cron_input/cron_created_tasks/cron_note_write_receipt）、`crate::sha256_hex`、`crate::parse_model_report`、`crate::prompts::cron`；被 `src/hub/cron.rs` 使用（validate/watched_tasks/input_version/should_review/output_versions/settle，L463–611）；`settle` 先按 `parse_model_report` 解析（整段 JSON 或自然话末尾附的完整 JSON 对象），失败时用 `parse_truncated_model_report` 容忍仅缺收尾括号的截断（字符串内截断仍报格式无效）。

### `src/integrations/tailscale.rs`（726 行）
- 读取深度：部分读取（SSH 执行段；其余未逐行）。
- 职责：Tailscale CLI 适配器：跑 `tailscale status --json` 做设备发现与目标解析，跑 `tailscale ssh` 做连通探测与远端命令执行；目标没开 Tailscale SSH、没有可校验的 host key 时自动回落普通 `ssh`（accept-new）。把 CLI 的原始 JSON/报错收敛成结构化快照与分类错误，外层不直接碰原始输出。调用方只见 `crate::reach`。
- 关键类型/函数/常量（按功能块）：
  - CLI 调用：`run_status`（L18，`tailscale status --json`，私有）；`run_ssh`（L38，无超时，探活用）；`ssh_exec(target,command,timeout)`（L43，`rumi_reach ssh` 用，必带硬超时）；两者共用私有 `run_ssh_bounded`（L47，超时杀进程并回 `[ssh_timeout]`）；`reach_probe`（L71，`ssh target true` 连通探测，返回 target/exit_code/stdout/stderr）。
  - 目标解析：`resolve_destination`（L81，user@host → `user@IP`）；`parse_target`（L92，拒 `-` 开头、控制字符等注入形态）；`valid_user`（L111）；`normalize_host`（L118，小写、去尾点与 `.local`）；`peer_names`/`peer_ips`（L123/L130）；`resolve_peer`（L138，IP 精确匹配或名字前缀匹配，0 个报 target_resolution_failed、多个报 target_ambiguous 并附排序候选）；`peer_address`（L178，优先 Tailscale IP，再 DNSName）。
  - SSH 用户配置：`SshConfig`（L197，deny_unknown_fields，仅 `ssh_users` 映射）；`load_ssh_config`（L202，优先 `~/.rumi/runtime/config/tailscale.json`，NotFound 回落旧位置 `~/.rumi/tailscale.json`，坏 JSON 不掩盖）；`resolve_user`（L222，显式 user 优先，其次配置唯一匹配；冲突或缺失报 ssh_user_required，绝不尝试本机用户名）。
  - SSH 执行与错误分类：`ssh_command`（`tailscale ssh target sh -lc '<quoted>'`，单引号转义保参数完整）；`host_key_unknown`（stderr 命中 host key 严格校验失败）；`plain_ssh_command`（回落系统的 `ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=…`，目标没开 Tailscale SSH 时使用）；`execute_ssh(process,timeout)`（stdout/stderr 各一线程读，主线程 50ms 轮询 `try_wait`：stderr 出现 check 授权链接即刻 kill 子进程而不藏住链接，带 timeout 时到点 kill 并回 timed_out）；`ssh_error_category`（四类：tailscale_check_required（login.tailscale.com 或 https+check/authenticate 等）、ssh_user_denied（permission denied 等策略拒绝，不换用户重试）、network_unreachable（timeout/no route 等）、ssh_failed 兜底）；`ssh_result`（失败 stdout 截 4000 字符；exit=255 或 check 类才保留分类；成功 stdout 截 12000、stderr 截 4000，均 `clip_output`）。
  - Peer 快照：`PeerNode`（L457，key/host/dns_name/online/ips）；`from_summary`（L467）；`display_name`（约 L492，HostName → DNSName 去尾点 → 首个 IP → key 兜底，不留空不写「—」）；`probe_host`（约 L503，IP 优先，再 DNSName、HostName）；`primary_ip`（约 L512）；`matches`（约 L520，主机名/MagicDNS 全名或首段/IP 任一命中）；`peer_nodes`（L539，只读快照入口，run_status 保持私有）；`node_summary`（L551，收敛为 host/dns_name/online/os/user/tailscale_ips）。
  - 测试（L493–617）：配置迁移优先级与坏 JSON 报错、快照字段同源、display_name 兜底链、matches 命中面、probe_host 优先级、host key 失败触发普通 ssh 回落。
- 上下游：依赖 `crate::process_util::clip_output` 与外部 `tailscale` CLI；被 `src/cli/channel/mod.rs`（reach_probe）、`src/hub_tunnel.rs`（resolve_destination）、`src/client/tui/hub.rs`（peer_nodes/PeerNode，`/hub` 设备发现段与候选链比对）使用。

## 本组要点 · 10a（供主文档）

- **cron 定义留在集成层，到点交 Hub 调度普通任务**：`integrations/cron` 三个子模块（mod 数据、edit 建改校验、expr 表达式、progress watch 判定）都只加工数据，不调度不派发；`src/hub/cron.rs` + `src/hub/scheduler.rs` 到点取定义建普通任务卡，人工通道与 `rumi_cron` 工具共用 edit 的同一套合并/校验。
- **落盘路径与实测常量**：定义 `log/cron/<id>.json`（tmp+rename 原子写），全量运行记录 `log/cron/runs/<id>.jsonl`（同 run_id 后写为准）；定义内摘要 `RECENT_RUNS = 20`（mod.rs L20）；id ≤128 字符白名单（`safe_id` L343）；默认时区 `Asia/Shanghai`（L273）、默认调度 `0 3 * * *`、失败或受阻连续未推进自动暂停 `pause_after = 3`；watch 上限 256 任务/128 笔记，结论 ≤16000 字节、字段 ≤4000 字符；expr 只支持固定偏移时区（上海 +480 分钟），扫描窗口 `SCAN_DAYS = 366*30` 天，`@every` 最小间隔 1 分钟。
- **self_heal 已下线**：新输入拒收（`SELF_HEAL_RETIRED`），旧定义读到即强制停用（enabled=false、next_run=0），legacy 字段仅保可读与迁移。
- **tailscale 是 CLI 适配器不是协议**：外层只拿 `PeerNode` 快照与分类错误（check 授权/用户被拒/网络不通/一般失败），SSH 用户必须显式或配置唯一匹配，绝不猜本机用户名；配置文件优先 `~/.rumi/runtime/config/tailscale.json`，回落旧 `~/.rumi/tailscale.json`。
