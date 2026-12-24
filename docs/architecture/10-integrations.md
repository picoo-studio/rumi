# 10 · 集成层（cron 定义与 tailscale）

本册覆盖 `src/integrations/` 全部 6 个文件：cron 定义/表达式/编辑/进度与 tailscale 探测。cron 定义留在集成层，到点交 Hub 排入独立 cron 执行槽运行，不创建任务卡。
集成层只放「外部世界的接入与数据」：cron 子模块负责定时任务定义、表达式解析、建改校验与 watch 运行判定，全部只加工数据，不调度、不派发——到点由 Hub（`src/hub/cron.rs`、`src/hub/scheduler.rs`）取定义，排入独立 cron 执行槽运行并记入 `log/cron`，不创建任务卡。tailscale 子模块是 Tailscale CLI 的适配器，负责设备发现（Peer 快照）、目标解析与 SSH 连通探测，供 Hub 隧道与 TUI 设备页使用。`mod.rs` 仅做模块声明，两个子模块互不依赖。

### `src/integrations/mod.rs`
- 职责：集成层入口，仅声明 `pub(crate) mod cron;` 与 `pub(crate) mod tailscale;` 两个子模块，无任何逻辑。
- 关键类型/函数/常量：无（纯模块声明）。
- 上下游：被 `src/lib.rs` 挂载；下游是 `cron/` 与 `tailscale.rs`。

### `src/integrations/cron/mod.rs`
- 职责：定时任务定义与运行记录的数据层。定义存 `log/cron/<id>.json`（写 `.{id}.json.tmp` 再 rename 原子落盘），运行记录追加 `log/cron/runs/<id>.jsonl`；字段全带 serde 默认，旧文件缺字段也能读。本模块只管数据，不调度。
- 关键类型/函数/常量：
  - 常量：`SELF_HEAL_RETIRED`（self_heal 已下线的提示文案）；`CRON_ZOMBIE_REAPED = "定时运行僵尸轮已收口"`（僵尸轮兜底收口的结构化 reason 前缀，由 `src/hub/cron.rs` 写入）；`RECENT_RUNS = 20`（定义内只留最近 20 条运行摘要，全量在 jsonl）。
  - 定义侧类型：`Schedule`（默认 expr `"0 3 * * *"`、human「每天 03:00」）；`OnMiss`（Skip/RunOnce，默认 RunOnce 只补一次）；`OnOverlap`（Skip/Queue，默认 Skip）；`OnFail`（默认 `notify: true`、`pause_after: 3`，失败或受阻连续 3 轮自动暂停，0 = 不暂停）；`Decision`、`CardStep`（含 `dry` 试跑标记）、`CardTemplate`（执行说明含 `text` 正文原样透传卡面）、`CreatedBy`。
  - 运行侧类型：`Trigger`（Schedule/Catchup/Manual/Dry）；`RunStatus`（Skipped/Started/Ok/Checked/NoChange/Progress/Blocked/Failed/AwaitConfirm(仅读旧)/Stopped）；`RunStatus::observed`（Ok/Checked/NoChange/Progress/Blocked 算「有观察结果」）；`RunStatus::stalled`（Failed/Blocked 算本轮没推进，计入连续未推进；受阻同时仍算观察，输入基线照更）；`Watch`（显式本地输入：task_ids、follow_latest_task、notes、output_notes、recheck_minutes）；`LessonCandidate`/`LessonVerdict`/`LessonRecheck`（历史 self_heal 遗留字段，仅保可读）；`CronRun`（run_id/due_at/fired_at/trigger/task_id/job_id/status/input_version/output_versions 等）。
  - `CronDef`：id/name/schedule/tz（默认 `"Asia/Shanghai"`）/runner/card/on_miss/on_overlap/on_fail/time_budget_minutes（单轮时间预算分钟数，0 = 按节拍自动取 70%）/enabled/dry_run/next_run（ms 缓存）/last_due（跨重启去重）/fail_streak/paused_reason/`legacy_self_heal`（保留旧标记防旧门控定义变无门控）/watch/runs；任务线忙不再是字段：cron 占独立 cron 槽，到点即派（旧 `defer_when_busy` 退役，磁盘上带这个键的旧定义照旧可读、写出时丢掉）。
  - 方法：`from_input`（拒收带 self_heal 的新输入）、`retired`、`round_budget_ms`（单轮时间预算：显式分钟数优先，否则按本轮节拍 70%）、`human_duration` / `timeout_reason`（收尾结论文案，写明单轮超时与已到进度）、`last`、`record`（按终态维护 fail_streak 与自动暂停：stalled 累加并到 pause_after 暂停，其余 observed 清零；同 run_id 覆盖否则追加；淘汰超出 RECENT_RUNS 的旧摘要但不淘汰未结束的 Started 运行）。
  - 落盘函数：`safe_id`（非空、≤128 字符、仅 ASCII 字母数字/`-`/`_`）；`dir(log)`（返回 `log/cron`）；`save`（tmp+rename）；`load`（retired 定义强制停用并写 paused_reason）；`load_all`（按 id 排序、坏文件跳过）；`append_run`（追加 `log/cron/runs/<id>.jsonl`）；`load_runs`/`read_runs`（同 run_id 后写为准、保持首次出现顺序）。
- 上下游：依赖 serde/serde_json 与标准库；被 `src/hub/cron.rs`（调度）、`src/hub/scheduler.rs`、`src/agent/tools/cron.rs`（rumi_cron 工具）、`src/cli/channel/cron.rs`（人工通道）、`src/ledger/archive_clean.rs`、`src/prompts/cron.rs` 使用；子模块 edit/expr/progress 在此声明。

### `src/integrations/cron/edit.rs`
- 职责：定时定义的建改与读侧投影。人工通道（`rumi channel cron`）与对话工具（`rumi_cron`）共用同一套合并/校验逻辑，不开第二套；只加工定义数据，不派发、不写盘（落盘由调用方交给 Hub）。
- 关键类型/函数/常量：
  - 入口与校验：`require_id`；`parse_def`（from_input + validate_def）；`validate_def`（pub(crate)，供 Hub 创建期静态干跑校验复用；card.title/card.goal 要么全空走 name，要么都不能空，防空卡）。
  - 读侧投影：`list`（返回 id/name/enabled/next_run/schedule 摘要）；`show`（定义 + 全量 runs）；`with_update_receipt`（回执补 changed 现值与「只影响下一次运行」的 scope 语义）。
  - 合并核心：`merge_update`（递归对象合并，未知字段报错）；常量 `CARD_ALIASES`（5 个顶层照收的 card 字段：steps/no_go/scope_note/goal/text）、`CARD_ONLY`（3 个必须写 card. 前缀的字段：title/kind/decisions）、`RUNTIME_KEYS`（7 个 hub 自维护的运行期字段一律拒改：id/created_by/runs/last_due/fail_streak/paused_reason/next_run）、`SAVE_KEYS`（11 个可 patch 顶层字段：name/schedule/tz/runner/on_miss/on_overlap/on_fail/time_budget_minutes/enabled/dry_run/watch）。
  - `normalize_patch`（顶层别名与嵌套 card 归一，同字段两处写拒收，self_heal 拒收，`defer_when_busy` 已退役直接报错）；`inspect_card_patch`（card 子键值校验 + 回执现值摘要；`acceptance` 键直接拒收（已随验收链路删除，不再可写）；text 空串合法表示清正文）；`validate_steps`（pub(crate)，供 Hub 创建期静态干跑校验复用；n 从 1 起连续唯一、deps 指向存在的 n 且不许自依赖、title/target/check 不能全空）。
  - `update_def`（load → retired 拒 → normalize → inspect → merge → 反序列化校验 → 回执贴改后现值；校验不过盘上不动；watch 从无到有时先铺 `Watch::default` 再合并，`watch: null` 可整体清除）。
  - 测试（`mod tests`）：扁平/嵌套写法等价、text 透传与旧定义缺省、步骤连续性与 deps 校验、acceptance 键拒绝（`acceptance_patch_rejected_and_empty_no_go_items_rejected`，已随验收链路删除）、未知/分层/运行期键拒绝、watch 增量合并与清除。
- 上下游：依赖 `super`（load/load_all/read_runs/CardStep/CronDef/Watch/SELF_HEAL_RETIRED）；被 `src/agent/tools/cron.rs`、`src/cli/channel/cron.rs`、`src/hub/cron.rs`（`cron_tool_local`）与 `src/hub/dispatch/relay_record_tests.rs` 使用。

### `src/integrations/cron/expr.rs`
- 职责：cron 表达式解析与下次运行计算。支持 5 段（分 时 日 月 周）`*`/`n`/`a-b`/列表/`*/n`/`a-b/n`，周 0 与 7 都是周日，日与周同时受限按标准 cron 取「或」；简写 `@yearly/@monthly/@weekly/@daily/@midnight/@hourly/@every 1h30m`；时区只支持固定偏移，不涉及夏令时。纯计算，无 IO。
- 关键类型/函数/常量：
  - 常量：`MIN_MS = 60_000`；`DAY_MIN = 1440`；`SCAN_DAYS = 366 * 30`（10980 天，覆盖 2 月 29 日恰逢某周几的 28 年周期）；`WEEK`（中文星期表）。
  - 类型：`Spec`（Fields 或 Every(ms) 固定间隔）；`Fields`（min/hour/dom/month/dow 位图 + dom_any/dow_any）。
  - 解析：`field`（段 → 位图）；`num`；`every`（s/m/h/d 单位，不足 1 分钟按 1 分钟）；`parse`（简写展开 + 5 段解析，dow 位 7 归并到 0）。
  - 时区与历法：`tz_offset`（UTC=0、上海/港台/新加坡等=480 分钟、东京/首尔=540，或 `±HH:MM` 且 h≤14、m<60）；`civil_from_days`（Howard Hinnant civil-from-days 算法，1970 纪元 → 年月日）。
  - 匹配与计算：`Fields::day_ok/time_ok/first_at_or_after/last_at_or_before`（按日扫描位图匹配，1970-01-01 是周四）；`next_after`（严格晚于 after_ms 的下次运行；Every 从 anchor 对齐）；`last_at_or_before`；`missed`（`(last_due,now]` 内有应运行时刻则只补最近一个；last_due=0 从未触发不补）。
  - 展示：`single`；`human`（「每天 03:00」「工作日 09:30」「每 2 小时」等，认不出回落原表达式）。
- 上下游：无内部依赖（纯 std）；被 `src/hub/cron.rs`（作为 cron_expr 计算 next_run/补跑）、`src/integrations/cron/mod.rs` 声明、`src/ledger/archive_clean.rs`（借 tz_offset/civil_from_days 做日期换算）使用。

### `src/integrations/cron/progress.rs`
- 职责：watch Cron 的输入观察与运行结论收口：校验 Watch 配置、对任务卡快照与笔记内容做版本指纹（sha256）判定是否需要复查，以及对 Rig typed prompt 抽出的结构化结论做证据核验（推进必须有真实交付回执）。
- 关键类型/函数/常量：
  - 观察侧：`append_report`（转调 `crate::prompts::cron::append_report`）；`note_name`（去 `.md` 后缀）；`validate`（至少一个输入；上限 256 个任务、128 篇输入/输出笔记，笔记名合法且不重复、任务号 `task::safe`）；`note_version`（笔记内容 sha256，拒绝符号链接等非普通文件）；`watched_tasks`（task_ids ∪ follow_latest_task 指向的最近一次 Progress 非 Dry 运行的卡）；`input_version`（任务快照字段 + 输入笔记指纹 + card 模板整体 sha256）；`should_review`（输入版本变了、或超过 recheck_minutes×60_000 ms 的全量巡检间隔才复查）；`output_versions`（业务输出笔记的当前指纹，可缺省 None）。
  - 收口侧：`CronConclusion`（`agent::llm` 里的 Rig typed 结论：Checked/NoChange/Progress/Blocked，各带 reason/evidence/next_step，Progress 可带 task_id 或 note）；`Settlement`（status/reason/task_id）；`settle_conclusion`（reason/evidence ≤4000 字符非空、Progress/Blocked 必须给 next_step；Dry 试跑不许记 Progress；Progress+task_id 必须核验本轮 job 的成功建卡回执与新卡快照（created_ms ≥ fired_at、未删除），缺 task_id 时仅当本轮恰有唯一成功建卡才补全；Progress+note 必须核验笔记内容变化且存在本轮写入回执；task_id 与 note 同时出现即拒绝）。
  - 测试：checked/no_change/blocked 各类结论、缺 task_id 时的唯一建卡回执补全、Dry 与双交付拒绝路径。
- 上下游：依赖 `crate::agent::llm::CronConclusion`、`crate::agent::tools::note`、`crate::ledger::task`（cron_input/cron_created_tasks/cron_note_write_receipt）、`crate::sha256_hex`、`crate::prompts::cron`；被 `src/hub/cron.rs` 使用（validate/watched_tasks/input_version/should_review/output_versions/settle_conclusion）；结论由 Hub 侧的 Rig typed prompt 抽取（`SessionCompletion::extract_typed::<CronConclusion>`）后交 `settle_conclusion`，本模块不再解析文本 JSON。

### `src/integrations/tailscale.rs`
- 职责：Tailscale CLI 适配器：跑 `tailscale status --json` 做设备发现与目标解析，跑 `tailscale ssh` 做连通探测与远端命令执行；目标没开 Tailscale SSH、没有可校验的 host key 时自动回落普通 `ssh`（accept-new）。把 CLI 的原始 JSON/报错收敛成结构化快照与分类错误，外层不直接碰原始输出。调用方只见 `crate::reach`。
- 关键类型/函数/常量（按功能块）：
  - CLI 调用：`run_status`（`tailscale status --json`，私有）；`run_ssh`（无超时，探活用）；`ssh_exec(target,command,timeout)`（`rumi_reach ssh` 用，必带硬超时）；两者共用私有 `run_ssh_bounded`（超时杀进程并回 `[ssh_timeout]`）；`reach_probe`（`ssh target true` 连通探测，返回 target/exit_code/stdout/stderr）。
  - 目标解析：`resolve_destination`（user@host → `user@IP`）；`parse_target`（拒 `-` 开头、控制字符等注入形态）；`valid_user`；`normalize_host`（小写、去尾点与 `.local`）；`peer_names`/`peer_ips`；`resolve_peer`（IP 精确匹配或名字前缀匹配，0 个报 target_resolution_failed、多个报 target_ambiguous 并附排序候选）；`peer_address`（优先 Tailscale IP，再 DNSName）。
  - SSH 用户配置：`SshConfig`（deny_unknown_fields，仅 `ssh_users` 映射）；`load_ssh_config`（优先 `~/.rumi/runtime/config/tailscale.json`，NotFound 回落旧位置 `~/.rumi/tailscale.json`，坏 JSON 不掩盖）；`resolve_user`（显式 user 优先，其次配置唯一匹配；冲突或缺失报 ssh_user_required，绝不尝试本机用户名）。
  - SSH 执行与错误分类：`ssh_command`（`tailscale ssh target sh -lc '<quoted>'`，单引号转义保参数完整）；`host_key_unknown`（stderr 命中 host key 严格校验失败）；`plain_ssh_command`（回落系统的 `ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=…`，目标没开 Tailscale SSH 时使用）；`execute_ssh(process,timeout)`（stdout/stderr 各一线程读，主线程 50ms 轮询 `try_wait`：stderr 出现 check 授权链接即刻 kill 子进程而不藏住链接，带 timeout 时到点 kill 并回 timed_out）；`ssh_error_category`（四类：tailscale_check_required（login.tailscale.com 或 https+check/authenticate 等）、ssh_user_denied（permission denied 等策略拒绝，不换用户重试）、network_unreachable（timeout/no route 等）、ssh_failed 兜底）；`ssh_result`（失败 stdout 截 4000 字符；exit=255 或 check 类才保留分类；成功 stdout 截 12000、stderr 截 4000，均 `clip_output`）。
  - Peer 快照：`PeerNode`（key/host/dns_name/online/ips）；`from_summary`；`display_name`（约，HostName → DNSName 去尾点 → 首个 IP → key 兜底，不留空不写「—」）；`probe_host`（约，IP 优先，再 DNSName、HostName）；`primary_ip`；`matches`（约，主机名/MagicDNS 全名或首段/IP 任一命中）；`peer_nodes`（只读快照入口，run_status 保持私有）；`node_summary`（收敛为 host/dns_name/online/os/user/tailscale_ips）。
  - 测试：配置迁移优先级与坏 JSON 报错、快照字段同源、display_name 兜底链、matches 命中面、probe_host 优先级、host key 失败触发普通 ssh 回落。
- 上下游：依赖 `crate::process_util::clip_output` 与外部 `tailscale` CLI；被 `src/cli/channel/mod.rs`（reach_probe）、`src/hub_tunnel.rs`（resolve_destination）、`src/client/tui/hub.rs`（peer_nodes/PeerNode，`/hub` 设备发现段与候选链比对）使用。
