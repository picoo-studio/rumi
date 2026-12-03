# 任务卡 v2：归并、验收闸门、步骤颗粒度 — 方案（草案）

**状态：** 草案；4 个产品分叉已拍板（见 E 节）
**需求来源：** 用户提出的三条要求（同一任务连续多轮归并；验收必填且可判定；步骤颗粒度）
**当前约束（2026-11-06 更新）：** 用户不做常规技术判断；任务由 agent 自主计划、实施和验证，不设置人工点完成关口，但必须结构验收。Todos 和验收共用 `acceptance` 原文及 `acceptance_result`（`text/result/evidence`），详情与房间「核对：」展示同一数据；步骤完成不代表核对通过。编排层收到完整核对后同轮收口：全部通过立即完成，即使模型仍写 continue，或本轮有新证据／实质改动；新证据与复用有效性在收口时处理，禁止生成影响核对待办或再派一轮任务。继续提示原样回传不算新证据，仅复用有效全过结果，不覆盖失败或未验证。未通过、未验证或缺证据直接 blocked；缺失／错误格式仅允许补一轮同轮收口的结构，不重跑业务任务，持久记录该机会，续派与恢复不重置，仍缺完整结果则 blocked，不再无限补报。自动续派保留结构化结果，显式启动／继续或新增需求使旧结果失效。不设置人工验收关口不是取消结构验收；blocked 核对失败不自动生成向人索要批准的问题。下文未实施的逐条人工确认、`draft/waived` 和人工验收闸门为旧草案，不再作为实施要求。
**现有模型：** `src/dispatch_log/task.rs`（TaskRecord）、`src/dispatch_log/control.rs`（check/record）、`rumi-core` 的 `TaskStep` / `PlanMeta`、`src/agent/prompt.rs` 的「任务卡」段

**任务控制边界：** 已持久化任务 ID 是独立边界，即使首个 job 引用更早的对话／任务，CLI 清单与 Hub 控制也按该任务操作；同一任务的历史 job ID 可定位该卡，不越过房间／私信可见性。显式 `blocked`／`paused`／`cancelled` 状态优先于旧 job 的 `accepted`；真实在途／排队项仍由 Hub 判定，不能直接删除。`stop` 将未结束任务记为 `cancelled`、清空续接待办且不自动续跑，之后可 `delete` 或显式 `start`；真正已验收任务不再 `stop`，可直接 `delete`。

**Current 进度展示现状：** 保留输入框上方的运行状态行；进展抽屉、状态行点击与待决提示点击入口仍停用，不拦截输入、粘贴或发送。待决清单使用现有独立入口。任务内部进度不进入聊天或触发私信未读，最终交付与错误仍正常提示；下文第二阶段的抽屉交互为旧方案，不代表当前启用状态。

**本机进程硬约束：** Copilot 执行子进程携带 `RUMI_TASK_EXECUTION`，由权限入口检查复合 shell 命令、绝对路径及常见 shell 包装；子进程中的 rumi CLI 在读取配置和启动前再次拒绝 TUI、服务安装／卸载及更新等生命周期操作，断线不自动启动本地 Hub。非任务进程的重载仍要求数据目录 `hub.json` 的启动配置与连接端口一致，缺失配置时即使强制重载也拒绝，不按某个固定端口识别保护对象。该约束不替代操作系统沙箱。

---

## A. 任务卡字段

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` / `title` / `goal` | str | 是 | 已有。goal = 一句动作+对象 |
| `decisions` | `[Decision{q, choice, why}]` | 否 | 技术取舍只写这里，步骤里不再讨论 |
| `scope` (`scope_note`) | str | 是 | 落点：仓库/模块/文件 |
| `no_go` | `[str]` | 否 | 禁区（不重启 hub、不 fmt 全仓…） |
| `acceptance` | `[Check]` | **是** | 见下 |
| `acceptance_state` | `ok｜draft｜waived` | 是 | draft = 模板补的、待确认；waived 需 `waive_reason` |
| `steps` | `[Step]` | 否 | 简单任务可无步骤；只留没做的，做完的折进 result 的「已做」 |
| `merged_from` / `merged_into` | `[id]` / id | 否 | 归并关系（B 节） |
| `kind` | `code｜query｜ops｜doc` | 是 | 决定默认验收模板 |

**进度单一写入者：** 计划只由 `rumi_plan` 更新。任务卡不设可单独写入的进度字段，原 `progress_status`／`progress_headline`／`progress_conclusion` 已移除；`rumi task list`／`show` 与 `rumi_task board` 的状态、现状、结论在读取时由 `status`、待确认问题和计划步骤汇总，旧记录里的同名字段忽略。不提供让模型或命令直接改进度的入口，避免任务卡与会话计划两本账对不上。

**计划与证据分层：** 步骤来自完整计划快照（通常 3–6 步，最后一步为「核对：…」），命令、文件与轮次只追加到当前步骤的灰色摘要，不扩大步骤总数；无计划的问答可保持零步骤。增删或替换产出须原位修订，并保留「计划变更：±N 步，原因：…」记录。详情默认隐藏步数与卡点汇总行，直接展示下方步骤；阻塞或失败时仅显示「阻塞：具体原因」，存在未回答且未撤回的当前问题时优先显示「待决：具体问题」。缺失原因明确显示「原因未记录」，不推测卡在第几步；已回答或撤回的问题不作为待决提示。关联步骤的 `acceptance_result` 按证据自动更新勾选；单独声明完成且无摘要证据不勾选。任务完成仍只取决于原验收与未处理事项，不以步骤勾选作为额外闸门。

**收尾折写（result 三段，steps 只留没做的）：** 每轮 job 终态落盘后多写一次（`dispatch_log/task_fold.rs`）：`result` 收成「本轮：」（这一轮结论，上限 2000 字，全文仍在 `log/t`）、「已做：」（累积清单，每条带文件/提交/卡号这类可核对落点）、「还差：」（剩余步骤 + 正文里写过的未做项）三段。`steps` 里 done/skipped 的项移进「已做」不再留在步骤里，带着未答决策的步骤留着，不然卡片上看不到待决问题；移走的步骤号同时从 `acceptance_result.step` 清零，免得下一次 verify 撞「步骤不存在」。幂等键是归一化后的清单正文，同一事实重复写回不新增行；清单按 6KB 截断、从最旧的丢，并在首行记「……更早 N 条已折叠」。折写只对长卡生效（有计划步骤、有验收清单，或已经按三段式写过），简单问答卡不动。写回是独立的一次落盘，失败只记日志、不回退本轮终态。失联/暂停/待决解除用说明覆盖 `result` 时保留已做与还差（`task_fold::with_note`），卡片仍能自解释做到哪。存量卡不回填，下一轮收尾自然生效。

`send_aide_message` 等待期间仅显示「正在发送 AIDE 消息」，不读秒，也不将心跳写入步骤；每次调用结束只保留一条结果记录（成功、失败或未确认）。真实工具等待状态、超时预算及错误信息不变。

**Check（验收条目）：** `{id, text, how, type, result}`
- `type`：`cmd`（命令退出码/输出）、`test`（测试名）、`visible`（界面/文件可见结果）、`manual`（只能人看，尽量少用）
- `how`：可执行判据，如 `cargo test deleted_task_stays_gone` / `rg -n "cleared" src/hub/jobs.rs` / 「tasks 页重进不出现已删任务」
- `result`：`pass｜fail｜unverified` + `evidence`（命令输出摘要或文件:行）

**Step（步骤）：** `{n, title, target, check, deps, parallel, owner_files, status, summary, agent, job_id}`
- `title`：一个动作；`target`：文件/模块 + 做什么
- `check`：本步验收（同 Check 格式，至少一条可跑）
- `deps`：依赖步骤号；`parallel`：可与哪些步骤并行；`owner_files`：本步独占文件
- 粒度：约一个提交，30 分钟–2 小时；改 >5 个文件或 >400 行要拆，<10 行且同文件的相邻步骤要并
- `status`：pending/running/done/failed/skipped（已有）

### 标准示例

```yaml
id: t-7f3a  kind: code  title: 任务页 dd 真删除
goal: dd 删除的任务在重进/重连/hub 重启后都不再出现
decisions:
  - q: 删除如何落盘   choice: 链上写 cleared + 记录 deleted:bool   why: task_list/view/pending 已认 cleared，最小改动
scope: src/hub/jobs.rs, src/dispatch_log/{control,task}.rs, src/client/tui/{tasks,input}.rs, src/cli/task.rs
no_go: [不重启 hub/TUI, 不 cargo fmt 全仓]
acceptance_state: ok
acceptance:
  - {id: a1, type: test, text: 删除终态任务后 view 不再返回, how: cargo test deleted_task_stays_gone}
  - {id: a2, type: test, text: 运行中拒绝删除, how: 同上测试内 check(Delete,"inflight")}
  - {id: a3, type: cmd,  text: 失败集合不变, how: cargo test 仅原 6 个失败}
steps:
  - {n: 1, title: 协议加 Delete, target: rumi-core protocol.rs TaskAction, check: cargo check, deps: [], parallel: [], owner_files: [crates/rumi-core/src/protocol.rs]}
  - {n: 2, title: hub 处理删除, target: hub/jobs.rs control_task, check: a1 a2, deps: [1], parallel: [3]}
  - {n: 3, title: TUI dd 发 Delete, target: tui/tasks.rs delete_key, check: cargo test sends_delete_to_hub, deps: [1], parallel: [2]}
```

---

## B. 归并机制

### B0 续派执行规则
- `continue + task_id` 必须验证目标存在、提出人及链归属；执行任务跨链只允许同一提出人显式并入未结束的房间任务（本任务收尾不续跑），目标为自身后代按成功处理，其余跨链拒绝。前台对话可显式选择同一提出人的已有任务，关联失败明确报错，不静默新建任务。
- 任务卡保留 `original_request`。前台续派的新要求按条追加到 `goal`，记录来源 job 与轮次；真正新增的验收仅按原文去重追加到 `acceptance`，不加来源轮次前缀、不替代原验收，也不从历史追加记录回补核对。`checkpoint.acceptance` 只供下一轮使用，不升级成原任务验收；旧前缀仅兼容展示。
- 链上已有执行项时，续派持久化到该任务的 `pending` 待办，不创建另一条排队任务；链空闲后按顺序派发。暂停期间不自动执行，任务页读取合并后的同一任务卡。
- `cancelled` 不自动续派；仅 `start`（CLI／`/task start`／Tasks「重启」或空格）显式重启，保留原任务 ID、历史、验收、步骤及游标。`resume` 仍拒绝 cancelled；旧执行未退出、任务已删除或重复启动均拒绝，旧取消回执与旧确认链接不得恢复执行或覆盖新执行。
- 所有入队入口（含续派、review、结果回传）统一解析执行身份：`runner` 保存 agent，`host` 保存其实际在线宿主；不以提出人补缺。未指定执行者时走可用 agent 解析，歧义或宿主不可用则明确报错，不入队。
- 守卫是结构化通知（JSON 中的 `kind=guard`），不是执行结果。只记 `guard` 过程日志/系统消息，不改状态、不结束在途执行、不创建结果回传；重复通知按来源 job 与原因去重，真实 runner 结果仍为状态依据。
- `task_result.from` / `runner` 必须是真实执行 agent，提出人单列 `asker`；guard 在生成与恢复回传事件时均丢弃。同源 review 按 `review_of` 查找在途/排队项，不依赖单个投递指针去重，指针丢失时修复关联而不重复入队。
- 进度摘要使用原始需求第一行或实际进展，不截取「原任务：」等指令模板前缀。

### B0.1 已实现：blocked task 进展区人工确认

- Tasks 页的三个任务池圆点紧随列表「运行中」分组标题，复用原运行/等待状态绘制；无该分组时不单独显示，其他页面位置不变。
- `waiting`（等待 AIDE 会话）与 `inflight`、`running`、`tool-wait` 同属「运行中」，保留暂停操作，不归入「已结束」；仅改变展示归类，不改调度状态。
- Tasks 页 `dd` 删除后，按删除前当前房间／私信、Executor 及待开始筛选后的列表顺序选中上方相邻任务；删除首项则选下一项，删空则清除焦点。分组标题和空行不参与选择。
- agent 通过任务协议给出结构化 `question: {prompt, options: [{id, label}], allow_input}`；最多16项，ID非空且唯一。每轮问题版本由 Hub 使用阻塞源 job ID 分配。旧 blocked 正文不自动解析编号，仍保留原文和聊天续接。
- Hub 在进入待决前解析并校验 `question`，将问题与 blocked 状态一起保存到原任务，再推送 Tasks 快照。缺失或无效的问题自动退回执行者补齐具体缺项、授权或取舍，不凭旧正文生成选项，也不制造用户决策。回传评审不生成或替换原任务的问题。
- `mark_blocked` 仅在存在未回答且未撤回的结构化问题时广播待确认系统提示，沿用黄色 `?` 路径，同一问题版本只提示一次；无待确认时仅归档阻塞原因并通知静默派发方，不广播「执行者 卡住了」，也不根据原因正文制造待确认。
- 技术恢复不因迭代预算耗尽转成用户待决；恢复步骤只交给执行者，缺少公开正文时聊天仅显示正在自动继续处理，不回显内部恢复指令。
- `Task.confirmation` / `TaskRecord.confirmation` 为可选字段，旧消息及落盘数据兼容。任务页以模态窗显示待确认问题、单选选项、自由文本和提交状态；回传评审不覆盖执行任务的问题、回答或状态。
- 按 `i` 或点击任务详情中的待确认入口打开模态窗；方向键或 Tab 切换，空格选中，Enter 选择后定位提交/提交回答，Esc 关闭并可重新打开。提交发出后关闭，发送失败保留窗口和草稿；输入支持文字、换行粘贴、光标移动和删除，与聊天草稿分离，按 `task_id + question_id` 保存会话内草稿。
- `TaskAnswer` 绑定 `task_id + question_id + submission_id`，Hub 按已连接提出人校验任务归属、blocked 状态、问题版本及回答内容。该问题存在时，「继续」不能绕过回答。不同提交或不同载荷不能重复回答；相同提交重试只返回同一接收结果。
- 回答和原任务的 `pending` 续接待办原子落盘后才回 `TaskAnswerReceipt`。执行者离线时仍保留待办，恢复可用后续派；原目标、步骤、验收、优先级和资源不变。**已提交仅表示已接收并进入续接，不代表任务完成。**
- 系统兑现确认或调度恢复旧的已答确认时，按原任务执行链收口：步骤全部完成（含跳过）、末执行 job 为 done/accepted 且原验收逐条通过，才记 done；否则原子保留 queued 与续跑待办，由同一调度器真正派发，不停在 planned。评审 job 不替代末执行相位，未答／撤回、暂停、停止及在途原任务不被自动续派。
- 发送失败/拒绝保留草稿；未收到回执时不允许改写结果未知的载荷，15秒后可重试同一提交。重连后的权威任务快照也可确认已接收。旧问题的回执不会修改新问题草稿。
- 本地编译与隔离 Hub/TUI 回归不需要重启运行中的 Hub。安装替换、部署及实际窗口验收不在源码实施权限内。

### B0.1.1 Tasks 展示层级

- 会话中的「已停止」终态附上任务快照标题及根任务 ID；快照尚未到达时先展示 job ID，快照到达后自动补齐。实时与历史回放一致，仅改变展示，不修改停止标记、任务状态或报错／引用入口。
- 运行中分组（含工具等待、等待 AIDE）的任务按调度优先级降序、创建时间升序、任务 ID 升序展示，不使用更新时间或快照传入顺序；选中任务按 ID 保持。协议携带持久化创建时间，旧 Hub 缺该字段时按零值及 ID 确定顺序；仅改变展示，不改变待开始队列和调度。
- 运行中任务（含工具等待）的列表标题前显示与待开始排队任务一致的 `P0/P1/P2` 优先级标记；无排队序号时不附加序号，不改变任务排序或调度。
- 「待开始」列表的全部任务（排队、计划、预约、暂停、已取消及 `[WIP]` 行）均展示实际 `P0/P1/P2` 优先级，默认优先级也显示；有排队序号时保留序号，无序号时只显示优先级，不改变排序或调度。
- Tasks 各状态任务行在优先级／设备后、标题前显示任务大小；详情及 `rumi task list/show` 使用同一静态计量函数和格式，`--json` 的 `context_bytes` 输出原始字节数。计量任务记录自身的目标、原始需求、需求更新、待续请求、范围、禁区、资源、依赖、步骤、事件、确认问答、验收及核对结果、结果、检查点、引用和 AIDE 记录中的字符串值的 UTF-8 字节数；不计 JSON 键、结构开销、展示标题、计量字段、时间戳或执行提示。任何状态及新旧记录读取即有值，无需执行端组装或回报；同一记录重复读取不变。1024 字节为 KB，1024 KB 为 MB，保留一位小数。Cron 预约不是已生成任务，不显示任务大小。
- 静态计量展示需要新版本 Hub／TUI／CLI，不依赖 runner 回报，不自动重启任何进程。上述优先级展示两项保留自任务 16，本卡只叠加大小标记及窄屏标题保留，不改变其调度语义。
- Tasks 页的待决分组标题后显示实际任务数，沿用标题弱文字样式；数量按当前房间／私信及 Executor 范围内的 blocked 分组统计，随任务快照更新，为零时沿用隐藏空分组的行为。
- 多设备时，Tasks 各组列表在标题前展示 `@设备`，详情展示 `agent@设备`，设备来自 Hub 实际派发连接并持久化到任务记录；不按执行者名称、owner 或派发目标猜测。设备筛选使用同一记录，已结束任务的设备离线后仍可追溯；未派发及旧记录缺设备时不补猜，单设备不增加标注。`rumi task list/show` 同步展示已记录设备。更新二进制后，Hub 与查看 Tasks 的 TUI 均需单独重启才生效；不自动重启，旧记录不追溯补写。
- Tasks 与 Cron 共用分组顺序：「待裁断 → 运行中 → 待开始 → 已结束」；「待裁断」仍对应原 blocked 分组。「待开始」标题后同行展示筛选 Tab：「全部」及当前房间／私信、Executor 范围内实际存在的「排队／计划／预约／暂停／已取消」，不存在的分类隐藏。点击直接选中，当前项高亮并反色加粗；窄屏通过两端箭头或筛选行上的滚轮切换，保持单行，极窄时裁剪标题并为筛选保留空间，不再用 `f` 循环切换。只筛本组，不主动重置列表滚动位置或仍可见的选中任务；内容缩短时仅限制到合法滚动边界。数据更新使当前分类消失时恢复「全部」。任务池圆点仍只附在「运行中」标题，不改变状态、计数或调度。
- 临时派发的 `[WIP]` 行统一归入「待开始」的「计划」筛选，不计入「运行中」任务；形成正式任务并清除标记后，按真实状态归类，排队任务仍在「待开始」。排序、分组、二级筛选和键盘定位共用该规则；真实执行状态、进度、控制动作和后台任务池占用不变，阻塞及完成／错误状态仍在原分组，暂停、取消只调整列表归组。
- 首行不展示「目标」标签，`Task.title` 摘要与列表标题同源，正文亮度加粗、轮次标签保持 `mist` 加粗；其余 `goal` 使用 `mist`。仅当完整首行与标题一致时去掉重复首行，其他内容完整保留并换行。
- 长目标默认折叠标题及主目标正文，摘要最多六行、不超过详情高度的约三分之一，并按其他详情所需高度缩减，优先让底部信息一屏可见。底部固定按钮及 `e` 展开／收起，全文与持久化数据不变；切换任务恢复折叠，短目标原样展示。追加输入和当前决策不截断，其他详情本身过长时仍可独立滚动。
- 任务详情不超过20步时全部展示；超过20步只展示最早15步和最新5步，中间连接线显示「已折叠n个步骤」。保留原步骤序号、状态及完整总数，不改任务数据；折叠区的当前待决问题单独保留回答入口，实时进展及最近结果仍可见。
- 任务详情不展示「执行全文」，也不读取 `log/t` 中的原始执行日志；底层日志继续保留，目标、步骤、进展、待决、Todos 及任务元信息不变。
- 步骤序号按当前展示的最大位数右对齐；折叠提示、步骤说明及换行续行的点状标记与序号后的点同列，折叠提示正文与步骤正文同列。仅折叠提示上下各留一空行，空行保留连接线及与步骤序号点同列的点状标记；普通步骤、说明和续行不额外隔行，不改变步骤正文、状态及折叠边界。
- 多轮目标按持久化的「新增要求（来源 … 第 … 轮）」边界展示，复用对话的 `│` / `└` 连接线；来源用 `dim`，追加正文用 `mist`，换行和空段保留。追加输入仅去掉完整重复的主目标或此前目标前缀，不按片段相似度删字；普通正文不作轮次解析。不修改持久化目标或追加记录。
- 聊天区 rumi 回复按任务快照的 `id` / `job_id` / `jobs` 归属复用 `│` / `└` 连接线，不受轮次或五分钟间隔限制。交错话题只连接各自回复，不重排消息、不跨话题合并引用；房间与私信隔离，无归属信息保持独立，不按正文猜话题。实时消息和历史回放共用此规则，普通参与者仍按原五分钟连发规则展示。
- 实时进度使用 `accent`；分节标签、时间和历史步骤说明保持原样（弱文字为 `dim`），暂停原因仍为 `dim`，不伪装成实时执行。
- 轮次标签仅在详情首行最前展示为 `[R{n}]`，替换「第 n 轮」，无轮次数据时不补标签；列表不展示，不修改轮次数据或限制逻辑。首行复用多样式换行和选区复制，窄窗口不截断全文。同步、连续标题更新和重连使用同一展示路径。
- 步骤摘要仅为「过」，或失败步骤摘要仅为「失败」时，不展示该冗余状态文字；保留状态符号、字体、配色、正文、失败原因、实时进度、其他摘要及原始数据。
- 详情拖选复制复用 Current 页选区高亮：选中字及跨行空白显示主题背景，反向拖选一致，取消后恢复；复制文本与操作不变。无色终端以反色标识范围。
- Tasks 详情顶部留一行、右侧留两列空白，分栏与仅详情模式一致；正文、滚动条和底部操作使用同一内缩区域，列表布局与任务行为不变。定向回归：`cargo test --locked --lib task_detail_leaves_top_and_right_padding_in_both_pane_modes -- --test-threads=1`。
- Ruminations 底栏只放按键操作，距正文留 2 行空白，顺序按使用频率排：`↑↓ 选择` → `tab 切页` → `␣ 状态` → `c 追问` → `v 事件／回详情` → `dd 删除` → `r 改派`，条件项（`t` 推理）排在末尾；`待决` 计数与 `n 新任务` 不再占底栏。按键提示只出现在底栏：详情正文、底部控件、弹窗内不写按键（弹窗按钮只留动作名，仍可点）。定向回归：`cargo test --locked --lib ruminations_bottom_hints_are_frequency_ordered_without_state_labels`。
- Tasks 页按住 Cmd 点击任务可逐项多选／取消，选中项显示 `✓`；已有单选 A 时，首次 Cmd 点击 B 即同时选中 A、B，原单选项排在新项之前；预约行不纳入多选。普通点击恢复单选，Esc 清空多选，切页或 Executor 筛选重置多选。至少两项后按 Cmd+G，选择某个来源的完整目标，或输入新主题目标，Enter 提交结构化 `TaskMerge`，Esc 取消。Hub 按已连接提出人和会话校验来源，从最新权威快照按选择顺序以 `<< #n 任务意图` 整合，保留来源 ID、原范围、约束、进度及每条原验收；原子保存一个待开始的新任务后才发布系统信息，不以用户身份新增对话，也不自动启动合并后的任务。新记录的 `merged_from` 是清单投影依据：来源从桌面和 CLI 清单移除，刷新、重连、历史恢复及删除合并卡后均不复活；来源记录及执行链仍可按 ID 追溯，在途和待执行项不暂停、不取消、不删除。新任务启动及实际出队时重检来源执行和资源冲突，冲突时排队，不抢占；继承原依赖，已隐藏来源仍可完成自己的续接。发送失败不提前隐藏来源；Hub 校验或保存失败明确报错，清单不变。不覆盖 Current 草稿；预约行不可合并，房间／私信隔离，私信系统提示按原会话恢复。Ctrl+点击／Ctrl+G 提供等价入口；本机 macOS 在事件采集时读取 Cmd 状态以补足 SGR 鼠标协议，但终端若截获 Cmd 点击或 Cmd+G，须先释放对应快捷键，或使用 Ctrl。
- 来源终态会从 Hub 的 live job 表移除，保留的完成／失败／取消任务快照不阻塞合并任务；仍在执行、排队的来源链或持久续派待办继续构成门闩。同执行者、同目录的独立任务可共用后台槽位，只有任务链或显式资源冲突才串行。周期检查重评队列并显示具体等待原因，主编辑连接断开后使用同一人的在线编辑连接。
- 复用现有真彩、256 色、16 色及无色主题降级；无色时保留标题加粗、分节与状态文字，不新增全局色阶。

### B0.2 终端词条第一阶段（已接入）

- 协议骨架增加 `TaskQuestion.version/title/default_option/explanations`、`TaskOption.cost/explanation`；旧数据字段默认空，仍可读取和回答。声明词条元数据的新问题必须提供单行标题、每项独立代价及有效默认项；不从标签猜测代价。
- 说明采用 `what/why/impact/related` 四段，相关位置为类型化的说明、文件、命令、消息引用。引用的说明必须存在；命令引用只供查看，不代表执行授权。词条单行字段拒绝控制字符，不能通过内容注入终端转义。
- 新问题的 `id` 和独立 `version` 均由 Hub 使用阻塞源 job ID 分配，忽略生成者提供的值。`TaskAnswer.version` 必须与当前问题完全一致；旧落盘问题的空版本只接受空版本回答，不能用于回答新问题。
- Hub 与保存入口共用归属、版本、状态和载荷校验；旧版本拒绝发生在续接构造之前，不写入、不派发。`TaskAnswerReceipt.rejection` 区分 `updated/processed/rejected`，保留原有 `error` 文案和旧回执兼容。相同提交重复送达仍仅接收一次。
- TUI 聊天流渲染待决词条卡（最多四行）：选项反色下划线（默认加粗带 ▸），说明普通下划线，异常红色下划线，失效灰色无下划线；代价写在全角括号内且不是链接。
- 选项链接绑定 task/question/version；点击发出 `TaskAnswer` 并回显「回复对象：任务·问题」。失效链接只提示「该问题已处理」，不发送。说明/异常打开底部约 1/3 屏抽屉（四段 + 相关位置），最多两层，Esc 逐层返回，不进聊天流。
- 输入框上方常显「当前待决：N 个」，有焦点时附「回复对象：…」。Tab/Shift-Tab 在词条间移动，Enter 触发，→ 展开选项说明。OSC 8 URI 挂在词条命中上（`rumi://term/v1/…`），画面正文不嵌入转义以免吃列宽。
- macOS/Linux 外部入口为 `rumi open URI`；OSC 8 链接附来源窗口标识，本机私有套接字只转发给原窗口，复用同一归属与版本校验。说明引用同时绑定说明 ID 与索引，窗口或说明已失效时拒绝，不转投其他窗口。系统 URL handler 只保留手动配置入口，不自动安装或重启。
- 第二阶段并发门禁：按本窗口首次收到问题的顺序，最多两个未答问题可操作；其余灰显「排队中，前面还有 N 个」，不加入 Tab 循环、不输出 OSC 8 链接。鼠标、键盘、外部 URI 与任务详情提交共用队列校验；已答或失效后，队首自动获得操作资格，快照重排不会抢占队列。
- 当前页输入框为空且无图片时，`g` 打开底部待决清单；每行显示任务、问题、等待秒数、带非链接代价的默认选项和「稍后」。任务名、问题名及等待时长链接定位原词条卡，默认项复用绑定提交；「稍后」仅将本窗口的待决顺序移到队尾，不移动原消息、不改任务状态。等待起点取首次收到该问题时的任务更新时间，后续快照更新不重置。
- 待决计数与入口按当前房间／私信隔离；存在无富词条问题的待决任务时，`g` 或点击待决数转到 Tasks 并选中该任务，兼容无结构化问题及旧格式问题。没有待决时 `g` 正常输入；有文字或图片草稿时只展示待决数，不提示 `g` 快捷键，仍可点击查看且保留草稿。
- 清单使用 Tab/Shift-Tab、Enter、Esc 与鼠标，↑↓ 滚动；窄屏聚焦时横向揭示目标，仍保持每题一行。排队项灰显且不可越队操作；清单链接同样输出带来源和版本的 OSC 8，`locate/defer` 入口复用版本及队列校验。清单不向聊天流打印消息，不拦截已有输入中的普通 `g`。
- 第二阶段状态栏在输入框上方原地显示各任务名称、当前动作／状态与待决数；点击任务项打开底部约 1/3 屏的只读进展抽屉，展示当前进度、步骤与结果，不产生聊天消息。`p`（输入为空且无图片）打开进展，Tab/Shift-Tab 或 ←→ 切换任务，↑↓／滚轮滚动，Esc 关闭；窄屏被截断的任务仍可通过键盘访问。
- 已纳入任务快照的任务，其 Thinking/Note/Streaming/Replace 仅更新内部缓冲与进展展示，不渲染为过程气泡、不触发私信未读提示；房间和私信进度按当前视图隔离。普通问答继续使用原有展示，最终交付、异常及系统完成通知保留。`Accepted` 是发给静默派发方的回执，不追加聊天记录；最终正文由 `Done` 发布，实时接收与历史恢复保持一致。
- 第三阶段危险选项：代价含「不可恢复」「会覆盖」「会 push」「会删除」时，正文、待决清单、外部 URI 与任务详情提交先显示「将执行：选项（代价）」及回复对象；仅再次按无修饰的 Enter 提交。Esc 或五秒超时取消，不发送、不锁定新草稿；鼠标连点、按键重复与粘贴不能代替确认，确认时重新校验问题归属、版本、状态和队列。
- 第三阶段撤回：输入框为空、无图片且没有正在编辑的确认回答或抽屉时，`u` 发送本窗口最后一次已送出的回复，绑定完整 task/question/version/submission 与载荷；正文、清单、URI、任务详情共用该记录，不按当前焦点猜测目标。重复按键不提交，失败保留目标供重试，成功回执不能清除后发的新回复。
- Hub 在与派发共用的锁内，仅允许原提出人撤回仍在持久待办或排队中的匹配回复；标记 Inflight（发出 Job 前）即视为已执行，此后包括任务结束都拒绝撤回。撤回标记与待办移除原子落盘后才确认，队列恢复及派发再次检查标记，队列清理失败也不会执行已撤回提交。原问题和回答作为已撤回历史保留，旧链接不复活，旧回答重发不会续派；任务无其他待办时转为暂停。
- 合并任务 `merge-1a1aed70c1b-1e` 本轮明确授权仅覆盖撤回，不重启；异常重试去重、五分钟运行及外部终端实机与最终人工验收仍待完成，不将授权或阶段测试视为整体完成。

### B1 当前任务指针
- 每个会话（person × scope × peer）一个 `current_task: Option<id>`，存在 `log/task/_current.json`（hub 持有，重启可恢复）。
- 显式设置：任务详情页回车、`/task <id>` → 绑定；`/task new` → 清空并下一句建新任务；任务 done/accepted/deleted → 自动清空。
- 指针只影响「下一条消息归到哪」，不改任务状态。

### B2 规则表（按顺序，命中即停）

| # | 规则 | 结果 |
|---|---|---|
| R1 | 消息含任务 id（`t-xxxx` / `[id]`） | 归该任务 |
| R2 | 显式 `/task new` 或「新任务/另外一件事」 | 新任务 |
| R3 | 指代词（刚才那个/继续/上一个/它/这个 bug）且指针非空 | 归指针 |
| R4 | 指针非空，且该任务运行中、同 agent、距上条 <10 分钟 | 归指针 |
| R5 | 关键词命中：消息里的文件路径/模块名/目标词与某个未结束任务的 scope/goal 重叠 ≥2 个 token，且只有 1 个候选 | 归该任务 |
| R6 | 纯寒暄/问答（无动词祈使、<8 字、问号结尾且无文件名） | 闲聊，不归 |
| — | 都判不了 | 交给 B3 |

### B3 本地模型分类契约
- 输入（JSON）：`{message, pointer: {id,title,goal}|null, candidates: [{id,title,goal,scope,status,updated_ago_min}] (≤5，未结束优先、按时间), recent: [最近 3 条消息摘要]}`
- 输出（严格 JSON，schema 校验）：`{"label": "task"|"new"|"chat", "task_id": "<候选内 id 或空>", "confidence": 0..1}`
- 规则：`task_id` 必须在候选内；解析失败、越界或 `confidence < 0.6` → **必须问用户一句**「归到 X 还是新任务」（TUI 一行选择，不阻塞输入）；不默认建新任务。模型不生成任何其他文本。
- 每次判定写 `log/task/<id>.log`：`route:<rule|model> label conf`。

### B4 合并操作
- 任务页「合并到…」（选目标任务）/ `rumi task merge <src> <dst>`，走 hub `TaskAction::Merge{into}`。
- 效果：src 记录 `merged_into=dst`、状态 `merged`（tasks 页隐藏，可在 dst 详情看到来源）；dst `merged_from += src`；src 未完成步骤追加到 dst（标 `from: src#n`）；验收条目按 text 去重后合并到 dst，`acceptance_state` 取较差者（draft 优先于 ok）；dst 已有的 ok 条目不变，src 并入的 draft 条目仍需逐条确认。
- 合并后验收只看 dst 一份；src 的 job 链写 `cleared` 行防复活（同删除）。
- 本期不做拆分/撤销合并（已拍板）；合并前 TUI 二次确认。

### B5 数据落点（`log/task/<id>.json` 新增，均 serde default）
`decisions, acceptance_state, waive_reason, acceptance: Vec<Check>（兼容旧 Vec<String> → type=manual,result=unverified）, merged_into, merged_from, kind_hint`；`_current.json`: `{ "<person>|<scope>|<peer>": "<id>" }`。

---

## C. 验收闸门

```text
 建任务 ──► 有可判定验收? ──是──► ok ──┐
    │            │否                    │
    │            ▼                      ▼
    │   按 kind 套模板 → draft(待确认)  planned
    │            │ 用户逐条确认/改 → 全部确认后 ok      │ Start/派发
    │            │ 用户「不用验收」→ waived(记原因)
    ▼            ▼                      ▼
 启动闸门：acceptance_state ∈ {ok, waived} 才能 planned→queued；draft 停在 planned，toast「验收待确认」
    ▼
 执行 … 收尾：agent 必须逐条回报 a1..an = pass/fail/unverified + evidence
    ▼
 全部 pass → done；有 fail/unverified → blocked「验收未通过：a2,a3」；缺任一条 → blocked「验收未逐条回报」
```

- 「含糊」判定（纯规则）：条目为空，或去标点后 ≤6 字且命中词表（完成/做好/搞定/可以用/没问题/ok），或无 `how` 且 type≠manual。
- 默认模板（draft，**逐条确认**，不提供一键全收；任一条未确认仍算 draft）：
  - **改代码**：`cargo check --all-targets` 通过；`cargo test` 失败集合不扩大；新增/修改行为有 ≥1 个测试名；`git status` 只含 scope 内文件。
  - **查询**：给出结论 + ≥1 个来源（文件:行 / URL / 命令输出）；回答覆盖问题里每个子问。
  - **运维**：目标状态可用命令验证（如 `git log -1` 指定提交、`cargo build` 成功、进程/端口检查）；未触碰 no_go（未重启进程等）；有回滚说明。
  - **文档**：文件存在于指定路径；包含要求的章节标题（`rg -n "^## "` 列出）；无 TODO/待填。
- done 的唯一条件：所有条目 `result=pass`（waived 任务除外，记原因）。
- 当前完成门禁按 `TaskRecord.acceptance` 的每条非空原文核对 `rumi_plan.acceptance_result`（数组元素为 `{text,result,evidence}`），本次收尾结果落盘后供 Hub 与任务快照共用。缺项、重复、未知条目、非 `pass` 或空证据均拒绝完成；旧记录无逐条结果时仍需核验，不迁移其他任务状态。`waived` 尚未接入当前数据模型，不能绕过该门禁。
- 当前收尾缺失或错误的核对格式仅自动补报一轮，续派与恢复保留补报标志，仍不完整则 blocked；明确未通过、未验证或缺证据直接 blocked。全部通过同轮直接完成，本轮新增证据或实质改动不触发续派，不等待用户验收。真实待决问题、已有待办及落盘失败仍保留阻塞保护，不自动回答问题或绕过授权。
- 核对协议只包含原文、判定和证据（可附步骤归属），每条均须有证据或未验证原因，不设结语字段。正文总结不参与停判；任务详情保留 Todos 计数，下方直接展示同一组原文、判定和证据，不再显示「核对：」标签或渲染原始最近结果散文。运行进展、暂停原因和待决问题仍按原位置保留。
- 计划步骤和工具事件只记录执行过程，失败、未执行、没有工具事件或末次事件失败都不是独立完成条件；旧检查点不能覆盖本次验收。尚未处理的新要求与待决问题仍阻止收尾，不得靠验收回报吞掉。
- 存量扫描：`rumi task lint`（只读）列出 acceptance 为空/含糊的任务；`--fix` 写模板并标 draft（不改状态）。

---

## D. 接入点与 slice

| Slice | 内容 | 独占文件 | 验收 |
|---|---|---|---|
| S1 数据模型 | Check/Decision/acceptance_state/merged_* 字段，旧格式兼容反序列化 | `crates/rumi-core/src/protocol.rs`（PlanMeta/Task 字段）、`src/dispatch_log/task.rs` | 旧 json 可读；新字段往返测试 |
| S2 验收判定 | 含糊判定、模板、闸门（check 增加 Start 拦截）、收尾逐条对照 | 新 `src/dispatch_log/accept.rs`、`src/dispatch_log/control.rs` | 单测：空/含糊→draft；部分确认仍 draft；draft Start 被拒；waived 可启动；缺回报/fail/unverified→blocked |
| S3 rumi_plan 扩展 | 工具接受 decisions/acceptance(Check)/step.target/check/deps；收尾回报 `acceptance_result` | `src/agent/tools/plan.rs`、`src/agent/prompt.rs`（任务卡段） | parse 测试；prompt 快照 |
| S4 归并规则 | 指针 + R1–R6 | 新 `src/dispatch_log/route.rs`、`src/hub/dispatch.rs`（调用点一处） | 表驱动单测每条规则 |
| S5 模型分类 | 契约、schema 校验、降级 | 新 `src/dispatch_log/route_model.rs` | mock 模型：越界/低置信/坏 JSON 均降级 |
| S6 合并 | `TaskAction::Merge`、hub 处理、CLI | `src/hub/jobs.rs`（control_task 分支）、`src/cli/task.rs` | 合并后 src 不显示、dst 验收去重、重启不复活 |
| S7 TUI | 详情显示验收状态/判据/结果、模板条目逐条确认、「合并到…」（二次确认）、回车绑定指针、归并提问行、验收待确认 toast | `src/client/tui/{tasks,task_view,input}.rs` | 快照测试 + 按键测试 |
| S8 存量扫描 | `rumi task lint [--fix]` | `src/cli/task.rs`（S6 之后串行） | 临时目录 fixture 测试 |

依赖：S1 → (S2, S3, S4, S6, S7 并行)；S4 → S5；S6 → S8（同文件 task_cli.rs 串行）。protocol.rs 只由 S1 改。

**测试清单：** 旧记录兼容；含糊词表；四类模板；闸门 Start 拒绝/waived 放行；收尾缺项/fail/unverified 均 blocked；逐条确认（部分确认仍拦截）；R1–R6 各一例 + 冲突（R5 多候选→模型）；模型输出越界/低置信/坏 JSON 降级；合并去重与防复活；指针在 done/delete 后清空；TUI 详情渲染验收结果；lint 只读不改状态。验收统一：`cargo test` 失败集合不扩大。

---

## E. 风险与已拍板

**风险**
- 归并误判会把两件事搅进一张卡：R5 阈值保守 + 低置信必问；合并可在详情页看到来源。
- 闸门可能卡住紧急小活：允许一句「不用验收」→ waived（记原因）。
- 旧 agent 不按条回报会大量 blocked：上线初期对旧任务（无 Check id）只警告不拦截。
- protocol 新字段需 hub/TUI 同时重启。

**已拍板（产品约束）**
1. 归并判不准时问用户一句，不默认建新任务。
2. 有 fail/unverified 条目时停在 blocked，不标 done。
3. 合并本期不做拆分/撤销。
4. 默认验收模板逐条确认，不一键全收。

---

## 样例任务卡

### 1. tasks 页 dd 删除
```yaml
kind: code  title: tasks 页 dd 真删除  acceptance_state: ok
goal: dd 删除的任务重进/重连/hub 重启后不再出现
decisions: [{q: 落盘方式, choice: cleared 行 + deleted 字段, why: 复用现有过滤}]
scope: hub/jobs.rs, jobs/{task,control}.rs, tui/{tasks,input}.rs, task_cli.rs
no_go: [不重启 hub/TUI]
acceptance:
  - {type: test, text: 删除后重读磁盘不出现, how: cargo test deleted_task_stays_gone_after_reload}
  - {type: test, text: 未连上不删并提示, how: cargo test sends_delete_to_hub}
  - {type: cmd, text: 失败集合不变, how: cargo test → 仅原 6 个}
steps:
  - {n: 1, title: 协议加 Delete, target: rumi-core TaskAction, check: cargo check}
  - {n: 2, title: hub 删除, target: control_task Delete 分支, deps: [1], parallel: [3]}
  - {n: 3, title: TUI dd 发送, target: tasks.rs delete_key, deps: [1], parallel: [2]}
```

### 2. hub 避免替换有任务的旧 hub（已实现，按 src/cli.rs 回填）
```yaml
kind: ops  title: 自动换 hub 时不顶掉有在跑任务的旧 hub  acceptance_state: ok
goal: 客户端连上本机旧 build 的 hub 时，有活跃任务就延后替换，旧 hub 继续服务
decisions:
  - {q: 什么算旧 hub, choice: hub_is_old：hub.json 记录的 exe 与当前 exe 相同且 build（mtime+大小）不同, why: 只换同一安装的旧编译，不碰别的二进制/无 hub.json 的老 hub}
  - {q: 什么算在跑, choice: job_is_active：phase ∈ queued/inflight/thinking/streaming/pulse/note 且 6 小时内（ACTIVE_WINDOW_MS）有更新, why: 更老的多半是崩掉留下的残行，不该永远挡住换 hub}
  - {q: 有任务时怎么办, choice: defer_replace 记 HUB_NOTE「有 N 个任务在跑，hub 待空闲后再换」，本次不换, why: 下次连上且空闲时再换；显式 /reload（reload_hub）不走这条}
scope: src/cli.rs（ensure_hub → replace_stale_hub；仅 loopback 才尝试替换）
no_go: [不 kill 有任务的 hub, 不改端口约定, 不新增 --force（显式 /reload 即强制路径）]
acceptance:
  - {type: test, text: 有活跃任务延后替换、6 小时外残行不算, how: cargo test stale_hub_replace_waits_for_active_jobs}
  - {type: test, text: 只有同 exe 不同 build 才算旧, how: cargo test hub_is_old_only_for_same_exe_and_different_build}
  - {type: test, text: 旧 hub.json 无 launch 字段可读, how: cargo test reload_reads_legacy_hub_meta_without_launch}
steps:
  - {n: 1, title: 判旧, target: cli.rs hub_is_old + exe_build/build_stamp}
  - {n: 2, title: 活跃任务计数, target: cli.rs job_is_active/active_jobs（读 jobs::query）, parallel: [1]}
  - {n: 3, title: 延后替换与提示, target: cli.rs replace_stale_hub/defer_replace/take_hub_note, deps: [1,2]}
```

### 3. P4 归并
```yaml
kind: code  title: P4 同一任务多轮归并  acceptance_state: draft   # 模板补全，待确认
goal: 连续多轮对话自动归到同一任务卡，判不准时问一句
decisions:
  - {q: 判定方式, choice: 规则优先 + 本地模型候选内分类, why: 可测、可解释}
  - {q: 指针存储, choice: log/task/_current.json, why: hub 重启可恢复}
scope: 新 jobs/route.rs, jobs/route_model.rs; hub/dispatch.rs 一处调用
no_go: [模型不得输出候选外 id, 不改聊天留档格式]
acceptance:
  - {type: test, text: R1–R6 各有命中用例, how: cargo test route::}
  - {type: test, text: 模型越界/低置信/坏 JSON 降级为提问, how: cargo test route_model::}
  - {type: visible, text: 「继续刚才那个」归到当前任务, how: tasks 页该任务步骤/记录出现新轮次}
steps:
  - {n: 1, title: 指针读写, target: route.rs Pointer, check: 单测}
  - {n: 2, title: 规则 R1–R6, target: route.rs classify, deps: [1]}
  - {n: 3, title: 模型分类契约, target: route_model.rs, deps: [2]}
  - {n: 4, title: dispatch 接入, target: hub/dispatch.rs, deps: [2,3]}
```

---

2026-11-02 · 拍板人：用户

---

## F. 会话转持久任务（已实现）

会话连续运行超过 180 秒且本轮已有 `rumi_plan` 时，在下一次补全边界（`on_completion_call`）触发：

- 客户端发 `ClientMsg::PromoteTask`，hub 把 inflight 的聊天 job 从 `chat` 翻成 `task`，按 `log/task/<id>.json` 建卡并写入步骤；
- 同一份计划注入当前会话上下文，并在之后的每个补全边界重放，直到本轮 settle；计划变了才再推一次，避免刷屏；
- 转换只做一次；整轮重来会重建 hook，重复请求按刷新处理（幂等），不重复建步骤；
- `rumi_plan` 为空时不转换；前台会话和已经是任务的会话不参与；
- 进度仍由步骤汇总（见“进度单一写入者”），转换只改 job 归属，不新增进度写入方。
