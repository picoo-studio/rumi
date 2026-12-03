# 工具职责图

分工判据：工具描述只写调用那一刻必须看到的自身契约——参数硬约束、会被拒绝的条件、返回值怎么判读、配额数字。同一意图在多个工具之间的选择、失败后改道、跨工具的先后顺序，只写在这里。同一件事不在两边各写一遍。

## 持久状态

### `rumi_task`

- 用途：跨会话任务状态、分派与正式验收。任务状态与验收结论写入任务记录；进度不单独写入，读取时按 `rumi_plan` 的步骤和任务状态汇总。
- 继续和恢复用 `resume` 或 `start`，没有 `continue`。
- `answer` 只提交任务卡当前的待确认项；AIDE 自己的追问不走这里。
- 为任务产出方案或结论类笔记后，补一次 `kind: note` 的 `link`；关联只在任务侧做。
- `verify` 的写入权只给工作区主人或该任务负责人；其他身份被拒后不要重试，把结论、证据和任务 id 交回主人或负责人代签。
- 任务 `runner` 是 `rumi` 时，`verify` 显式传 `from: "rumi"` 一次即可写入；省略 `from` 会退回任务 `source.from`，身份不匹配必被拒。
- 调用回执只说明请求被受理；判断工作结果回读任务记录。
- 已结束任务不再出现在任务列表和列表筛选里（只剩待决、运行中、待开始）；要查已完成任务用 `board` 的 done 区。

### `rumi_plan`

- 用途：当前会话内的目标、范围、步骤、进度和待检查清单。计划与步骤只经此入口更新。
- 需要跨会话跟踪的工作建成 `rumi_task`；当前会话的一次性步骤清单留在这里。
- 会话里的待检查项不构成正式验收。

### `rumi_note`

- 用途：长期规则、约定、项目资料和日记，用 PARA 前缀命名。持久笔记的唯一入口，不塞进 bot 记录或工作区文件。
- 取笔记前先 `list` 确认名字，不猜文件名；`get` 不存在的笔记只回报「笔记不存在」。
- `R-` 只有写了 `summary:` 才进开场注入；不写 summary 的纯概念篇（词条表）不进开场，按需 `get`。开场预算按 summary 总量算（默认 2000 字），撞了先精简 summary，不按篇数算。
- 命名、内化与迁移纪律见 `R-笔记规范`。

### 短记忆与笔记的边界

- 只存短的身份：bot 身份文本 `display_name` ≤40 字、`description` ≤200 字；超长直接拒绝，不截断。
- 可复用的知识、规则和约定一律写 `rumi_note`，不塞进 bot 记录。

## 协作会话与执行端

### `rumi_bot`

- 用途：bot 身份、普通 bot 会话和 bot 间消息。
- 任务执行走任务工作流，不用 `start_session` 另开会话。

### `rumi_aide`

- 用途：AIDE 会话的创建、查看和交互，用于餐饮模板工作，不用于修复 Rumi 仓库或执行 Rumi 代码任务。
- 绑定任务的会话：首条指令发出后交给任务流程，后续互动按 `rumi_task` 与 AIDE 追问的约定走。
- 未绑定任务的普通会话：`send`/`answer` 只作用于该会话，不更新任务卡，也不构成验收。
- 会话与任务的关联在任务侧做（`link`，`kind: aide`），不在会话侧另记。

## 设备与跨机路由

### 注册：设备怎么算在册

- 在线设备由 hub 现算：TUI（`--edit`）或 `rumi runner` 连上 hub 时上报 device 名，断开或标 silent 就从列表消失（`src/hub/presence.rs` `device_list`）。一台机器「已注册」= 它跑着连到同一个 hub 的 TUI 或 runner，没有需要手写维护的注册文件。
- `~/.rumi/linked-devices.json` 只是名称与标签目录：`rumi device sync` 读 `tailscale status --json` 写入设备名并保留已有 `roles`/`mcp_servers`；`rumi device role set --device NAME --roles ROLE[,...]` 写通用标签；`rumi device list` 打印 name 与 roles。它不代表在线，也不决定谁能接任务。
- 按设备下发的 MCP server 名单在 hub 的 `~/.rumi/mcp-configs.json[<device>]`；设备侧 `~/.rumi/mcp.json` 是本地实配。两处不一致是「工具缺席」的第一嫌疑：先比配置，再看客户端是否重连过。
- `rumi device status [--device TARGET]` 读 hub 汇总的源码、release 与进程状态；`--device` 取设备表里的字面名，不存在或不唯一直接报错。

### target 形态

- 两种：`owner/device`（设备级，设备表的 `target` 就是这个）与 `owner/device/agent`（精确到 agent，见该行 `agents[].target`）；owner 段可写 `*` 通配。
- 全等匹配，不做前缀、大小写或别名归一；`smc/SMC20502` 与 `SMC20502` 不是一回事。
- 同一 target 对上多个连接即歧义（报「对应多个连接，不能确定执行设备」），改用 `agents[]` 里更精确的 target。

### `rumi_reach`

- 省略 `target` = 列当前 hub 的在线设备，行字段 `owner`/`device`/`kind`/`roles`/`target`/`online`/`agents`/`sha`/`update_state`/`deployment`/`summary`；传 `target` = 探可达性。
- 路由调用方不能选：先走 hub，失败自动回落 SSH，返回 `route: "hub"` 或 `"ssh_fallback"`；回落时 `hub_error` 是 hub 侧原因，`result` 是 SSH 探测结果。
- `未配置 Hub 地址` 是硬错误，不回落（`src/agent/tools/devices.rs` `is_hub_unconfigured_error`）；其余 hub 失败才改走 SSH。
- 探测通过只说明能连上：`exit_code: 0` 不等于该机有 runner 空闲或能接任务；能否执行看 `rumi_task` 的 assignee 与在线状态，不拿 reach 当派发预检。
- 解析失败一次就问 SSH 用户名，不连试别名。

### 别的工具里的设备字段

- `rumi_cron.machine`：`machine_ok` 是双向子串匹配（`src/hub/cron/mod.rs:52`），昵称命中只是巧合，写跑 hub 的实机名；本机名依次取 `RUMI_MACHINE`、macOS 电脑名、`hostname`。空值不是「任意机器」——期望值为空时 `machine_ok` 返回 false，空 `machine` 的定时任务哪台都不跑。
- 任务卡：仓库卡只改派给 `rumi`，不按 `roles` 标签挑设备；`assignee_bot` 取 agent 名，设备只在 `reassign_to_bot` 里作为 target 出现。
- 跨设备笔记归属（`R-` 全设备副本、`P-` 按设备分工）以规则笔记 `R-跨设备笔记归属` 为准，本文不复制。

## 工作区

### 读取类：`read`、`search`、`list`

- 用途：读取、检索和浏览工作区内容；读文件、找代码优先用它们。
- 只覆盖主 checkout。路径落在主 checkout 之外（例如独立 worktree）改用 `shell`，不在同一路径重复重试。

### 写入类：`write`、`edit`、`shell`

- 用途：在授权范围内创建或修改工作区文件、执行本地命令。局部修改用 `edit`，新文件或整篇重写用 `write`。
- 读取主 checkout 之外的既有文件用 `shell`，配 `cwd` 与 `rg -n`/`sed -n`/`cat`；它不是默认的文件读取方式。
- 仓库里的文件用工作区工具操作；持久 notes 只能经 `rumi_note`。

### 落地：worktree 与 `rumi worktree`

- 一个任务一个 worktree、一条任务分支，各会话各在自己的 worktree 里改，互不争抢。
- 主 checkout 只做 `git pull --ff-only`、编译和跑 rumi；不在上面改代码、不做 merge/rebase/stash。
- 落地在自己 worktree 内一条命令：`rumi worktree land`（rebase 到 origin/main 再推远端）。不 checkout main、不在主 checkout 里 merge——2026-12-02 两个会话同时抢主 checkout，留下 UU 冲突，任务卡因此卡住不能结案。
- 主 checkout 出现未提交改动就是被占用：不 checkout、不 stash、不 merge，只读并汇报。
- 改 worktree 里的文件必须走 `shell`：`read`/`write`/`edit`/`search`/`list` 只作用于主 checkout，用错会改到主 checkout。
- 收尾 `rumi worktree prune --apply` 清掉已终态、干净、已推的登记 worktree。

## Mind 文档

### 口径：`mind.maxiot-inc.com` 下的文档和表格只经 mind MCP 读

- 域名命中 `mind.maxiot-inc.com` 的文档、表格、目录，一律走 mind MCP；不走 `curl`、浏览器、本机/NAS 上的 mind 镜像副本——镜像不是真相源（2026-12-02 有会话改本地 `.../mind/...` 副本当作已落盘）。
- 工具名以服务端 `tools/list` 为准：调用或落笔前实连一次核对，不照抄技能文档和旧笔记；名字对不上先怀疑 server 配置没同步，不猜别名。本节工具名取自仓库内 `third_party/max-qa-agent/skills/mind-docs/SKILL.md`，2026-12-02 本机被 IP 准入挡住，尚未按 `tools/list` 实测。

### 读取：按输入形态选入口

| 输入 | 入口 | 硬约束 |
| --- | --- | --- |
| 文档直链 `/docs/<resourceId>`（含 `/spaces/<docSpaceId>/docs/<resourceId>`） | `mind_get_document` | 只传 `resourceId`；传 `docSpaceId` 触发 schema 校验失败 |
| 上一步返回 `documentKind: "sheet"` | 改 `mind_read_sheet` | 先取工作簿清单，再按 `sheet` + `range`（如 `A1:H100`）分页，`cursor` 未空就继续 |
| 项目文档 `/projects/<projectId>/docs/<resourceId>` | `mind_get_project_document` | 传 `projectId` + `resourceId`；按项目成员鉴权，空间无权限时仍可能可读 |
| 空间/目录路径导航 | `mind_list_spaces` → `mind_get_space_tree`（逐层传 `parentId`）或 `mind_get_project_tree` | 不用 `mind_list_documents` 猜：文件夹不在其中，标题索引滞后 |
| 文档内嵌图片（`blobId`、`blob://`） | 空间文档 `mind_get_document_blob`，项目文档 `mind_get_project_document_blob` | 都在对应文档域内取，不拼外链 |

- `heading` 只返回局部片段（`partial: true`、`revision: null`），不能用来判断「有没有某条」，也不能用于写回；整篇读取不带 `heading`。
- 长文先落会话本地副本再引用；后续轮次读副本，不重复跨网拉整篇。

### 写回：整篇覆盖

- 只在主人明确要求改 Mind 时写；测试执行与需求验收期间对 Mind 一律只读。
- Mind 没有局部补丁：`mind_update_document` 是整篇覆盖——先 `mind_get_document` 取完整正文和完整 `revision` 原样传 `expectedRevision`，写后独立回读核对 `revision` 变化、`updatedAt` 推进、长度与编号集合无断号；调用返回成功不算落盘。
- Markdown 表格后必须空一行，否则后续文本被吞进表格。
- 删除、改名、sheet 批量改（`mind_delete_*`、`mind_rename_document`、`mind_apply_sheet_operations`、`mind_import_document`）同样要显式指令；`mind_rename_document` 的入参是 `resourceId` + `name` + `syncDocTitle`，传 `title` 被拒且返回非 JSON 错误体。

### 连不上时怎么改道

- `403 {"message":"Your IP address is not allowed"}` 是网络准入（出口 IP 不在白名单），不是工具参数问题：不在同一入口重试、不改参数、不退回 `curl`/浏览器——根源在放行 IP，未放行前只能记录口径、无法核对工具名（2026-12-02 本机出口 `124.77.220.159` 对 `/`、`/docs/<id>`、`/api/mind/.../mcp` 全部 403，带 `Bearer` 令牌也一样）。
- 工具表里没有 `mind_*`：先按「设备与跨机路由 › 注册」比对 `mcp-configs.json[<device>]` 与本地 `mcp.json`，再看 TUI 是否重连过——`McpConfig` 只在握手时下发（`src/client/tui/reconnect.rs:110`），进程不重连就永远看不到新 server；2026-12-02 本地加了 mind 而 hub 侧配置停在旧版，工具一直缺席。
- 两处配置一致、连接也正常，才怀疑工具名或参数；此时回到 `tools/list` 核对，不在旧入口重复试。

## Android 真机（android-mcp）

### 口径：设备操作只经 android-mcp，先独占再动手

- 服务端是 `third_party/max-qa-agent/tools/android-mcp/android-mcp`（内嵌各架构二进制，脚本按 `uname` 自路由）。不退回 `adb` 直连，也不切旧 `app-execution-mcp`。
- 每次任务先 `list_devices({})` 看在线设备与 `occupied`，选定 `device_id` 后 `occupy_device` 拿 `device_token`，后续调用全程带上；收尾 `release_device`（本机白名单暂未放行这两个，见下条）。设备被别的会话占住就报告阻塞，不绕过锁。
- 待测 APK 与内置辅助应用 `dev.androidmcp` 严格分开：包名、版本、启动组件只从 `get_app_info(apk_path=绝对路径)` 或设备实装查询取，不从文件名、旧会话、辅助 APK 推断。
- 当前白名单只开只读 11 项；`install_app`、`start_app`、`act_node`、`swipe`、`click_coordinate`、`clear_app_data`、`uninstall_app` 都未开。需要时按「设备与跨机路由 › 注册」加白名单并重启 hub，不当场找替代通道。
- 白名单是服务端的子集，别把「没这个工具」当服务端没有：服务端 21 个工具，本地 `mcp.json` 的 `android-mcp.tools` 只列 11 个只读名，`occupy_device`/`release_device` 也不在其中（2026-12-03 本机二进制 `tools/list` 实测，schema 16,126B）。因此本机拿不到 `device_token`，除 `list_devices`、`get_app_info` 外都断在第一步；要真机交互先扩白名单并重连，不拿 `adb` 顶替。
- `clear_app_data`、`uninstall_app` 会清登录与业务数据；付款、下单、删除、提交这类产生业务结果的操作先要明确授权。

### UI 快照：node_id 属快照，错误码不是缺陷

- `observe_ui` 返回 `snapshot_id`、`raw_data_path` 和节点 `node_id`；`node_id` 只属于产生它的那次快照，换快照必须重新定位，数字相同也不能沿用。
- 三个错误分开读：`UNSTABLE_SNAPSHOT` 只说明这次采集没成（宿主自采 3 次、间隔 1/2 秒，不再叠 sleep）；`ACTION_OUTCOME_UNKNOWN` 表示结果未知，先 `observe_ui` 复查现状再决定，严禁直接重放点击或输入；`PROCESS_QUERY_FAILED` 是进程查询工具失败，不等于应用没在跑。
- `DRIVER_ACCEPTED` 或工具返回成功只表示动作已发出，不代表业务成功：每次状态变更后回读页面。
- `get_subtree`、`get_node`、`get_ancestors`、`search_nodes` 走快照离线数据，不带 `device_token`；限定目标节点与所需字段，不整棵粘贴。
- `take_screenshot` 只把 PNG 落到宿主并回路径，不回像素内容，不得声称已看截图。

## 应用 Trace（app-trace-mcp）

### 口径：先 import 再查，路径用返回的 report_path

- 用户给的 `.max_trace`（顶层 JSON 事件数组）先 `import_trace(file_path=绝对路径)`，成功后才用返回的 `report_path` 查询；`.json`、XML 不能当导入源，`.index.json` 可作查询路径。
- 十个工具的分工：`trace_overview` 先核事件数、时间范围、线程与调用树状态；`trace_hotspots` 找热点、`trace_events` 取可引用的 `event_id`；`trace_window`/`trace_scope`/`trace_tree` 看时序与作用域；`trace_patterns` 查重复、慢事件、帧预算、长尾、瀑布、并行；`trace_async` 查 Network 关联；`trace_compare` 比基线与候选。
- 翻页保持报告路径、过滤条件、排序、页大小不变，`next_cursor` 原样回传不解析；`trace_scope` 的事件和聚合成两套游标（`cursor` / `aggregate_cursor`）。
- 时间单位是微秒，除 1000 得毫秒；跨线程或存在重叠的事件不能直接累加 inclusive 当墙钟。
- 本机已接：`mcp.json` 与 `mcp-configs.json` 的 `mac`/`永杰` 段都写了 `app-trace-mcp`，10 个 `trace_*`／`import_trace` 全放行；工作目录 `~/.rumi/app-trace`（导入副本与索引落点）。开关与体检走 `scripts/maxqa.py enable|disable|doctor|demo`，改配后须重启 hub 才生效。
- 事件格式（2026-12-03 倒推并实测）：顶层扁平 JSON 数组，每条必填 `name`／`router`／`executionThread`／`origin`／`startTime`／`endTime`／`duration`，且 `duration` 必须等于 `endTime - startTime`，否则报 `inconsistent timing`；父子关系由同线程时间区间推断，写 `children` 嵌套会被丢掉（只见到根事件）。

### 判读：观测事实与推断分开写

- 指标口径：`incl` 含子事件、`excl` 是自身耗时（调用树没重建时为 `n/a`，不推断）、`p50`/`p95` 看常态与长尾、`max` 配 `maxEventId` 追单次异常、`busy`/`idle` 只统计普通同步点位。
- Network 等待不计入线程 `busy`、`frame_budget`、`waterfall`、`parallel`；`trace_async` 的 `possible-*` 只是启发式候选，置信度到 `high` 也不是因果；`trace_tree` 的同线程父子同样是时间推断，`tree=ambiguous` 时改看 `trace_window`/`trace_scope`。
- 结论要给报告路径、过滤条件、时间范围、关键指标和 `event_id`，把观测事实、分析推断、调用树不可用等限制分别写明。

## 定时任务

### `rumi_cron`

- 用途：定时任务的创建、查看、暂停、恢复、试运行和归档清理。
- `update` 只改 `patch` 里的白名单字段：`name`/`schedule`/`tz`/`machine`/`runner`/`card`/`on_miss`/`on_overlap`/`on_fail`/`enabled`/`dry_run`/`confirm_first`/`self_heal`。
- `goal`/`scope_note`/`def` 只在 `create` 时定，之后改报「不可更新字段」；顶层只接受 `action`/`id`/`from`/`date`/`name`/`def`/`patch`。目标改不了就新建一张，不连试字段。
- `machine` 是机器归属，不是设备 target：匹配规则与空值语义见「设备与跨机路由 › 别的工具里的设备字段」。

## 路由规则

- 一个意图只选一个入口；按各工具自身职责匹配，不因表面上都能操作就重复调用。
- 查设备、探到机只走 `rumi_reach`：不 `ssh` 直连凭记忆猜主机，也不把 `rumi device list`（配置目录）当在线表。
- 有持久任务上下文时，任务的继续、恢复、分派、答复和停止都走 `rumi_task`。
- 需要跨会话跟踪的工作建为 `rumi_task`；当前会话的一次性步骤清单放 `rumi_plan`。
- 正式验收只经 `rumi_task.verify`；`rumi_plan` 的待检查项不构成验收。
- 长期规则、约定、项目资料和日记进 `rumi_note`。
- 派发编码任务时写明「只记录问题、不改代码」，且需主人当轮明确指定范围；代码改动走 worktree，按 `R-code-workflow`。
