# Cron 定时任务：Tasks 页右侧 Cron 页 + 对话引导创建 — 方案（草案）

**状态：** 草案；5 项产品决策已拍板（见「已拍板」）；无待拍板分叉
**需求来源：** 用户 2026-11-02：Tasks 页右侧新增 Cron 页，可对话引导式创建定时任务；首个任务「每天清理一下最久远的 10 条聊天记录；清理前先分析一波，并反向思考 agents 策略改进和 rumi 机制改进，形成 PR 记录」
**约束：** 用户不做技术判断；不设阻止 agent 往后跑的硬上限，机制引导优先；状态机/规则优先，本地模型只做填槽和分类；信息不丢（清理=先归档）；SMC 不提交代码
**现有模型：** `src/dispatch_log/task.rs`（TaskRecord / TaskSource / SourceKind）、`src/dispatch_log/control.rs`、`src/hub/jobs.rs`（派发/归档）、`src/client/tui/tasks.rs`（Page::Current/Tasks，Tab 切换）、`src/client/tui/input.rs`（Tasks 页按键）、`docs/plan/task-card.md`

---

## 已拍板

1. **清理 = 归档后移除**：先导出到 `~/.rumi/log/archive/<YYYY-MM-DD>/` 并写索引，再从活跃列表移除；归档有保留期（默认 90 天，到期仅删归档目录，删前同样写索引）。
2. **改进直接切分支实施并开 draft PR**，不自动合入。
3. **固定在 Mac Studio 执行**（性能好且常在线）；SMC 不提交代码、不执行 cron。
4. **沿用任务卡决策**：到点自动建一个 `source=cron` 的普通任务，走任务卡 / 验收闸门 / 过程记录，可在 Tasks 里暂停、继续（空格键提示为 `␣`）；Tasks 不再提供 `qq` 终止入口，底层终止接口保留。
5. **不设硬上限**：不以轮数/时长强停 agent；用落盘引导、阶段进度、连续失败自动暂停等机制约束。

---

## A. 需求与非目标

**需求**
- Tasks 页右侧新增 Cron 页：列出定时任务（名称、人话计划、下次运行、上次结果、启用状态）；空格停用/继续选中规则，创建和其他管理走对话命令。
- 对话引导创建：问清做什么 / 何时 / 哪台机器 / 失败怎么办 / 是否通知，最后出确认卡片，确认后才落库。
- 每次运行 = Tasks 里一条「来源：cron」的任务，复用任务卡全部机制。
- 首个内置示例「每日归档清理 + 分析 + PR」（F 节）。

**补充点（已向用户提出，写入方案）**
- 清理语义：「最久远 10 条」= 按**已结束的任务 + 其会话**计（终态 done/failed/cancelled 且已验收或无需验收），按结束时间升序取 10；进行中 / paused / blocked / 未验收一律跳过。首次运行或清单异常（不足 10、含异常状态、索引写失败）时停在待确认，用户放行后才转全自动。
- 分析产出：结论必须引用具体日志片段（任务 id + 时间戳）；分类为 agent 策略 / rumi 机制 / 一次性噪声；每次最多 3 条高价值改进，写成任务卡格式（落点、改动、验收）；与历史提案 / 已合入 / 已拒绝去重；脱敏（令牌、密钥、绝对路径中的用户名等）。
- PR：固定模板（证据、问题归类、改动点、验收、风险）；分支名 `cron/<cron_id>/<YYYYMMDD>-<slug>`；draft；不自动合入；代码改动先在 Studio 过 cargo check/test/build 再开 PR。
- 运行层：hub 内调度器触发；时区 Asia/Shanghai；hub 未开 / 睡眠 / 重启错过时只补跑一次；上次未跑完则本次跳过并记录；失败只通知标红、不无限重试，连续失败 N 次（默认 3）自动暂停；机器归属字段固定 Studio，其他机器不执行。
- 数据落点：`~/.rumi/log/cron/<id>.json`（定义）+ `~/.rumi/log/cron/runs/<id>.jsonl`（运行记录），字段全带 `#[serde(default)]`，旧数据兼容。

**非目标（本期不做）**
- 秒级 / 分钟级高频调度（最小粒度 1 分钟，推荐 ≥1 小时）。
- 跨机器分布式调度、多机抢占。
- 自动合入 PR、自动删除归档以外的数据。
- 复杂依赖链（cron A 完成触发 cron B）。
- 直接改 `~/.rumi/agents/*.md`：只在 PR 描述里给出建议差异，由人确认后再改并两台同步。

---

## B. Cron 定义字段

`~/.rumi/log/cron/<id>.json`，结构 `CronDef`，全部 `#[serde(default)]`：

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | str | 是 | `c-<nid>`，不可改 |
| `name` | str | 是 | 列表显示名，如「每日归档清理+分析」 |
| `schedule.expr` | str | 是 | 5 段 cron 表达式（分 时 日 月 周），如 `0 3 * * *` |
| `schedule.human` | str | 是 | 人话，如「每天 03:00」；由 expr 规则生成，不靠模型 |
| `tz` | str | 是 | 默认 `Asia/Shanghai` |
| `machine` | str | 是 | 执行机器名（本期固定 Studio）；hub 只派给该机器的 runner |
| `card` | TaskCardTemplate | 是 | 任务卡模板：`title`、`goal`、`kind`、`scope_note`、`no_go[]`、`decisions[]`、`acceptance[]`、`steps[]`（同 task-card.md A 节格式） |
| `on_miss` | `skip｜run_once` | 是 | 默认 `run_once`：错过的多个周期只补一次 |
| `on_overlap` | `skip｜queue` | 是 | 默认 `skip`：上次未结束则本次跳过并记 run |
| `on_fail.notify` | bool | 是 | 默认 true：失败通知 + 列表标红 |
| `on_fail.pause_after` | u32 | 是 | 默认 3：连续失败 N 次自动 `enabled=false`，`paused_reason` 写明 |
| `enabled` | bool | 是 | 启用开关 |
| `dry_run` | bool | 否 | 定义级默认；为 true 时每次只出清单和分析，不动数据、不开 PR |
| `confirm_first` | bool | 否 | 默认 true：首次运行停待确认，放行后置 false |
| `created_by` | `{kind: chat｜slash｜builtin, from, at}` | 是 | 创建来源 |
| `next_run` | i64 ms | 派生 | 调度器计算并缓存，启动时重算 |
| `last` | RunSummary | 派生 | 上次结果摘要，列表直接读 |
| `fail_streak` | u32 | 派生 | 连续失败计数 |
| `paused_reason` | str | 否 | 自动暂停原因 |

**运行记录** `runs/<id>.jsonl`，每行 `CronRun`：`{run_id, cron_id, due_at, fired_at, trigger: schedule｜catchup｜manual｜dry, task_id, status: skipped｜started｜ok｜failed｜await_confirm, reason, ended_at}`。定义里不内嵌 `runs[]` 全量，只保留最近 20 条摘要（`runs[]`），全量在 jsonl。

**TaskSource**：`SourceKind` 新增 `Cron`（serde 未知值回落 Chat 保证旧客户端兼容），`from = cron_id`，`submission_id = run_id`。

---

## C. 运行时状态机与调度规则

**Cron 状态：** `enabled → (due) firing → running(task_id) → enabled`；`enabled ⇄ paused`（手动或连续失败）；`await_confirm`（首次 / 清单异常）→ 放行 → `running` 或拒绝 → `enabled`。

**调度器（hub 内，`src/hub/cron.rs`）**
1. hub 启动时读全部 CronDef，用 `tz` 重算 `next_run`；若 `last_due < 最近应触发点 ≤ now`，按 `on_miss` 只补一次（trigger=catchup）。
2. 每 30 秒 tick（睡眠唤醒后第一次 tick 自然补跑）；`now ≥ next_run` 且 `enabled` 时触发。
3. **防重复触发**：触发前先原子写 `last_due = due_at`（写 json 再 rename），同一 `due_at` 只触发一次；hub 重启后读 `last_due` 去重。
4. **机器归属**：只在 `machine` 在线时派给它的 runner；不在线记 `skipped(reason=machine_offline)`，按 on_miss 等下次上线补一次。其他机器永不执行。
5. **重叠**：上次 `task_id` 仍未终态（含 paused/blocked）→ 记 `skipped(reason=overlap)`。
6. **建任务**：按 `card` 模板生成普通 TaskRecord（source=cron），走现有派发、验收闸门、过程记录；用户可在 Tasks 里暂停 / 继续；通过底层接口手动终止不计入连续失败（fail_streak 不变）。
7. **结果回写**：任务终态时回写 `last`、`fail_streak`（ok 清零、failed +1）；达 `pause_after` 自动暂停并通知。不重试。
8. **时区**：只用 `tz` 计算，DST 不影响 Asia/Shanghai；表达式解析纯规则（自研 5 段解析或 `cron` crate，见 G）。

**无硬上限**：任务本身不设轮数/时长强停；长输出走已上线的落盘引导（f6f848b）；卡住靠任务卡 blocked + 通知。

---

## D. 对话引导创建流程

创建入口：对话输入 `/cron new <要做的事>`，创建中用 `/cron <回答>` 继续；确认卡后明确确认才保存。Cron 页没有新建快捷键。

**槽位表**

| 槽位 | 必问 | 默认 | 提取方式 |
|---|---|---|---|
| 做什么（goal + kind） | 是 | — | 本地模型分类 kind、抽 goal |
| 何时（schedule） | 是 | — | 规则优先：「每天 3 点」「每周一 9:00」「工作日」「每小时」正则 → expr；规则失败才让模型填，填完回显人话再确认 |
| 哪台机器 | 否 | Studio | 规则：在线机器列表 |
| 失败怎么办 | 否 | 通知+连续 3 次暂停 | 规则 |
| 是否通知 | 否 | 失败才通知 | 规则 |
| 验收 | 是 | 按 kind 模板（task-card.md） | 模板补 draft，逐条确认 |
| 首次先确认 / dry-run | 否 | 首次停待确认 | 规则 |

**规则**：每轮只问一个缺失的必问槽位；用户已说的不再问；模型只做填槽和分类，不决定是否落库。

**确认卡片**（落库前必出）：
```
新建定时任务：每日归档清理+分析
计划：每天 03:00（Asia/Shanghai）  机器：Studio
做什么：归档最久远 10 条已结束任务及会话 → 分析 → 最多 3 条改进 → draft PR
失败：通知并标红，连续 3 次自动暂停    首次：先停待确认
验收：见任务卡 4 条
[确认创建]  [改一下]  [取消]
```
确认后写 `cron/<id>.json`，回一句「已创建，下次运行 11-03 03:00」。

---

## E. TUI Cron 页布局与按键

**Tasks 与 Cron 联动（已拍板：两个页面，但联动）**
- **预约行**：Tasks 页「待开始」分组展示只读「预约」行，由各启用 Cron 的 `next_run` 生成，不单独存数据；仅 24 小时内的显示，格式如「今天 03:00 · 每日归档清理」「明天 09:00 · 每周依赖检查」。预约行不可启停/删除/运行，回车跳到 Cron 页并选中该规则，可按空格停用/继续，其他管理走对话命令。
- **Cron → 任务**：Cron 页每条规则显示上次运行结果；回车跳到该次运行对应的任务详情（`last.task_id`）。
- **任务 → Cron**：任务详情 `source=cron` 时顶部显示「来自定时：<名称>」，按键（Enter 于该行 / `g`）一键跳到 Cron 页对应规则。
- 每次运行就是 `source=cron` 的普通任务，Tasks 里的暂停/继续/验收照常。

**页切换**：`tasks::Page` 新增 `Cron`；`toggle`（Tab / BackTab / `/tasks`）循环 `Current → Tasks → Cron → Current`；新增 `/cron` 直达。标题栏页签 `当前 | 任务 | 定时`。

**布局**（沿用 Tasks 页左列表右详情）

配色沿用任务详情：分节标题为 mist 加粗，正文保持默认色，机器/创建者、普通运行记录与按键提示为 dim；失败标红，待放行/跳过为 gold，运行中为 accent。列表状态圆点与详情状态同步着色：暂停为 gold、启用为 online、运行中为 accent、待放行为 gold；选中项仅高亮名称与计划，保留状态圆点的独立颜色。无色终端仍通过 `●/○` 和状态文字区分。

```
定时任务                           │ 每日归档清理+分析
● 每日归档清理+分析  每天 03:00     │ 计划：每天 03:00 (Asia/Shanghai)  机器：Studio
  下次 11-03 03:00  上次 ✓ 11-02    │ 状态：启用   连续失败 0
○ 每周依赖检查      每周一 09:00    │ 最近运行：
  已暂停（连续失败 3 次）  上次 ✗   │  11-02 03:00 ✓ t-8a1 归档10/改进2/PR #41
                                    │  11-01 03:00 跳过（上次未完成）
                                    │ 任务卡模板：…
```
上次结果红色 = failed，黄色 = await_confirm / skipped。

**页面按键**（其余输入交给输入框；输入非空时 Enter 提交对话）

| 键 | 作用 | 备注 |
|---|---|---|
| ↑ ↓ | 选择 | 同 Tasks |
| ␣ | 停用/继续选中规则 | 仅输入为空、无图片且未创建规则时；只允许本人规则，忽略长按重复事件；不影响已派发任务 |
| Enter | 输入为空时跳到上次运行对应的 Tasks 任务 | |
| Tab / BackTab | 前后切页 | |
| 鼠标点选 | 选择规则 | |

**对话管理**：`/cron pause|resume|run|dry|approve|delete <名称或id>`。
分别暂停、恢复、立即运行、试跑、放行、删除定义（保留运行记录）。
纯规则解析，不依赖模型；精确 id 优先，其次精确名称（可含空格），重名必须用 id。
创建人可管理自己的规则；工作区主人和代主人执行的 rumi 可管理所有规则（含更新、运行、试跑、放行、暂停、恢复、删除）；其他用户之间互相隔离。沿用 Hub owner 检查和 `CronControl`；找不到、重名、无权限或发送失败均 toast。
空列表提示：「在对话里说：/cron new 每天03:00 做什么」。

---

## F. 首个内置示例：每日归档清理 + 分析 + PR

```yaml
id: c-daily-archive  name: 每日归档清理+分析
schedule: { expr: "0 3 * * *", human: 每天 03:00 }  tz: Asia/Shanghai  machine: Studio
on_miss: run_once  on_overlap: skip  on_fail: { notify: true, pause_after: 3 }
confirm_first: true  created_by: builtin
card:
  kind: ops
  title: 每日归档最久远 10 条已结束任务并提改进
  goal: 归档并移除最久远 10 条已结束任务及会话，产出 ≤3 条有证据的改进并开 draft PR
  scope_note: ~/.rumi/log（jobs、t、chat、index）；仓库 ~/Documents/GitHub/rumi
  no_go: [不重启 hub/TUI, 不动进行中/paused/blocked/未验收任务, 不自动合入, 不 cargo fmt 全仓, 不在 SMC 提交, 不输出密钥]
  decisions:
    - {q: 清理含义, choice: 归档后移除, why: 信息不丢}
    - {q: 改进落地, choice: 切分支 + draft PR, why: 人审后合入}
  acceptance:
    - {type: cmd, how: "archive/<日期>/index.json 含 10 条且每条文件存在、sha256 一致"}
    - {type: visible, how: Tasks 页不再出现这 10 条；进行中/paused/blocked 数量不变}
    - {type: cmd, how: "改进 ≤3 条，每条含任务 id+时间戳证据；去重表无重复"}
    - {type: cmd, how: "有代码改动时 cargo check/test/build 通过（已知 6 个失败不变），PR 为 draft"}
  steps:
    1 选清单: target=jobs/task 查询，按 ended_at 升序取 10 条终态且已验收的任务及其会话 → archive/<日期>/plan.json
      check: 清单 10 条，均为终态；首次或异常 → await_confirm
    2 归档: target=复制 jobs/t/chat 相关文件到 archive/<日期>/，写 index.json（id、标题、时间、文件、sha256）
      check: 每个文件 sha256 一致；失败则不进入第 3 步
    3 分析: target=只读 archive 内容，按 agent 策略 / rumi 机制 / 噪声分类，引用 id+时间戳，脱敏
      check: analysis.md 存在；每条结论有引用
    4 去重与选题: target=对比 data/cron/cron-proposals.jsonl（提案/已合入/已拒绝），选 ≤3 条，写任务卡格式
      check: 无重复；每条有落点/改动/验收
    5 移除: target=从活跃列表移除（复用 TaskAction::Delete 语义，标记 archived 指向归档路径）
      check: 验收第 2 条
    6 实施: target=Studio 仓库切 cron/c-daily-archive/<日期>-<slug>，改动 → cargo check/test/build
      check: 已知 6 个失败不变；agents/*.md 建议只写进 PR 描述
      deps: [4]  parallel: [5]
    7 开 PR: target=gh pr create --draft，模板：证据 / 问题归类 / 改动点 / 验收 / 风险
      check: PR 为 draft，链接回写 run 记录与 cron-proposals.jsonl
dry_run 时：只做 1、3、4，输出清单与分析，不归档、不移除、不开 PR。
```

---

## G. 现有代码接入点、slice 拆分与测试清单

| Slice | 内容 | 独占文件 | 依赖 | 可并行 | 独立验收 |
|---|---|---|---|---|---|
| S1 数据模型 | `CronDef/CronRun` + 读写（原子 rename） | 新 `src/dispatch_log/cron.rs` | — | S2 | 单测：旧 json 缺字段可读；未知 SourceKind 回落 |
| S2 表达式 | 5 段 cron 解析、next_run、人话生成、规则式自然语言→expr | 新 `src/dispatch_log/cron_expr.rs` | — | S1 | 单测：常见表达式、跨月、周、Asia/Shanghai |
| S3 调度器 | hub tick、补跑一次、防重、overlap、机器归属、结果回写、自动暂停 | 新 `src/hub/cron.rs`；`src/hub/mod.rs`（挂载 tick）；`src/hub/jobs.rs`（终态回调一行） | S1 S2 | S4 | hub 测试（假时钟） |
| S4 协议+TUI | `ClientMsg::Cron{list,toggle,run,dry,delete,approve}`、Cron 页、按键；Tasks「待开始」只读预约行（24h 内，回车跳 Cron）、Cron 回车跳上次运行任务、任务详情「来自定时：<名称>」跳转；协议需下发每条 Cron 的 `next_run`/`name`/`last.task_id` 预约数据（新字段带 serde 默认）；`SourceKind::Cron` 也在本 slice 加（会进任务协议） | `src/client/tui/cron.rs`（新）；`tasks.rs`（Page/toggle）；`input.rs`（分发）；`commands.rs`（/cron）；protocol | S1 | S3 | TUI 渲染/按键单测 |
| S5 对话创建 | 槽位机、确认卡片、落库 | 新 `src/agent/cron_wizard.rs`；prompt.rs 一段 | S1 S2 | S3 S4 | 单测：规则填槽、缺槽追问、确认后才落库 |
| S6 内置示例 | F 节模板 + 归档/移除工具 + 提案去重表 | 新 `src/dispatch_log/archive_clean.rs`；`data/cron/cron-proposals.jsonl` | S1 S3 | — | 集成测试：dry-run 不动数据；正式运行 sha256 一致 |

S4 改协议字段 → hub 与 TUI 需同步升级重启（由用户择时，不代为重启）；S1–S3、S5、S6 不改已有协议字段。

**测试清单**
- `cron_def_old_json_defaults`：缺字段 json 可读。
- `expr_next_run_daily_weekly_month_end`：next_run 正确（Asia/Shanghai）。
- `human_text_from_expr`：「每天 03:00」「每周一 09:00」。
- `missed_runs_catch_up_once`：停机跨 3 个周期只补 1 次。
- `same_due_fires_once_across_restart`：重启后不重复触发。
- `overlap_skips_and_records`：上次未终态时跳过并记 run。
- `wrong_machine_never_runs`：非 Studio 不执行。
- `fail_streak_auto_pauses`：连续 3 次失败自动暂停；手动终止不计。
- `cron_run_creates_task_with_source_cron`：任务来源 cron，走验收闸门。
- `first_run_awaits_confirm`：首次停 await_confirm，放行后跑。
- `dry_run_touches_no_data`：dry-run 后 jobs/t/chat 不变、无分支。
- `archive_index_sha256_matches`；`skips_running_paused_blocked_unaccepted`。
- `wizard_rule_fills_schedule`；`wizard_confirms_before_persist`。
- TUI：三页切换、Cron 空输入时空格停用/继续且非 owner 拒绝，字符/编辑/粘贴进入输入框且不误触控制、对话六种控制按名称/id 发送和非 owner 拒绝、快捷键提示和鼠标点选、确认后才保存、24h 预约行与 Enter 联动。

---

## H. 风险

- **误删**：清单选错 → 首次待确认 + 只选终态已验收 + 先归档校验 sha256 再移除 + 保留期。
- **重复触发/漏触发**：依赖 `last_due` 原子写；睡眠唤醒时间跳变用 tick 补跑兜底。
- **PR 噪声**：每次 ≤3 条 + 去重表 + draft；长期无价值提案靠「已拒绝」记录收敛。
- **证据泄露**：分析与 PR 描述强制脱敏；PR 只引用 id/时间戳，不贴原始日志全文。
- **Studio 不在线**：只记 skipped，等上线补一次；不漂移到 SMC。
- **协议升级**：S4 需 hub+TUI 同步重启，旧 TUI 看不到 Cron 页但不影响任务运行。
- **agents 策略改动**：`~/.rumi/agents/*.md` 不在 git，本期只在 PR 描述给建议，人确认后手动改并两台同步，避免两机漂移。

## 待拍板

无。（默认值如保留期 90 天、连续失败 3 次、每日 03:00 沿用对话引导；Cron 页支持空格停用/继续，其余管理走对话。）

## 复盘产物自动建卡（已实现）

cron 普通运行完成时，Hub 读取终稿中的 `RUMI_PROPOSALS <单行 JSON 数组>`，
复用 `jobs::task::save` 原子保存独立修复任务。无该标记不建卡；dry-run、失败、
取消、blocked 不建卡也不恢复原业务任务。此节替代 F 节「复盘后直接实施」：
复盘单次收口，不自行生成只读核对／续审链，不自动合入代码。

```json
[{"action":"fix","card":{"title":"修复虚构计数","goal":"虚构灯塔不重复计数","kind":"code","scope_note":"fiction/lighthouse","no_go":[],"acceptance":["虚构计数正确"],"steps":[]},"files":["fiction/lighthouse.rs"],"territories":["fiction/lighthouse"],"checks":[{"type":"test","text":"虚构计数正确","how":"cargo test fictional_counter"}],"product_decision":false,"large_change":false}]
```

完整输出行须以前述 `RUMI_PROPOSALS ` 开头。`action=fix` 才建卡，`review` 只记录
在原终稿，不建后续任务；未知 action 或损坏 JSON 明确通知并把本次运行记失败，
不自动重试。先校验全部提案再保存；保存失败明确报错，已成功保存的卡由稳定 ID
去重，不覆盖。后续人工再次运行也不会恢复已删除、已结束或已被人工修改的同卡。

G1 为单领地且 1–2 个文件，或纯 `agents/*.md` 文案；每条验收均须有对应的
`cmd/test` 和非空 `how`。产品取舍、大改、其余跨模块／范围不清／非自动验收均归 G2。
本期两类均创建 **planned**（不自动 queued）；G2 在结果和禁区／执行正文中标记
「待人审，未经明确授权不得启动实施」。任务保留原验收、范围、禁区、决策、步骤、
逐项验收方式、来源 task/run 引用，文件作为资源领地；执行者继承实际运行任务。
去重键为提出人、规范空白后的目标和排序去重的相对文件路径，不绑定人名、
机器名、cron ID、运行 ID 或具体业务词。修复卡不携带生成提案契约，避免递归产卡。

定向验收：`cargo test --lib hub::cron::improve::tests::cron_improve`。
