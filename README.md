# rumi

A multi-client chat room. One machine runs the hub. Desktop clients can attach a local Copilot and own the workspace. Other clients only chat.

The wire format and the chat TCP client live in `rumi-core`. The `rumi` binary (hub and TUI) uses that crate.

HTTP ingress listens when `--http-port` is greater than 0. Tool approvals follow the permissions allowlist below.
### Local-first workflow (design in progress on `local`)

This workflow is **not implemented**; there is no supported `/workflow` command yet. **Human review is only two files:** [requirements (G1)](docs/local-first-workflow-requirements.md) and [plan (G2)](docs/local-first-workflow-plan.md). Former spec/baseline content lives as appendices inside those two files—see [docs/README.md](docs/README.md). The optional [`scripts/prepare-local-model.sh`](scripts/prepare-local-model.sh) is manual environment preparation for Ollama/local-intent experiments, not part of workflow execution and not authorized by the current plan.

## Context the agent sees

Each room or DM job gets a bounded pack with labeled sections, not the archive dumped in whole. Budgets live in `src/agent/prompt.rs`.

`rumi-bot` unifies the former `@rumi` and `@copilot` entry points and is
automatically mounted on the active editing workspace. Both old names remain
routing aliases; completion and the mount table use `rumi-bot`. Bare room
messages use it too. All three names share one independent conversation lane
and the global three-task background pool.
Authorized tasks use the normal tool-enabled Copilot prompt directly, without
a mandatory EDIT/CHAT classifier or editor-only scope. Standalone conversation
can use the conservative no-tool lane described below.
Editing grants and `permissions.json` still apply. A completed answer is
published once, without a second copy as a system notice.
Identity prompts tell agents not to prefix or sign replies with their names;
the interface omits the redundant rumi sender label, while keeping timestamps,
reply links, and other agents' names.

### 任务报告

桌面提供 **current / tasks / cron** 三个页签：current 显示会话与当前计划，
tasks 页左侧显示任务列表，右侧显示选中任务的详情，不占用 current 页空间。
列表仅展示状态与事项；上方「全部 / agent」页签按执行者筛选，页签较多时可在页签行滚轮切换。
列表上下各留一行空白，内容与右侧滚动条之间留一列空白；当前分组标题吸顶，滚到下一组时替换。
Cron 列表沿用 tasks 的列宽、留白、分组、滚动条和 `›` 加粗选中态；
保留启用/暂停圆标、计划摘要及右侧定时详情，↑↓ 选择、空格停用/继续、Enter 查看最近任务。
Cron 页不显示输入框、不接收输入或粘贴；Tab 返回 current 后可用 `/cron` 对话管理，切页保留草稿及图片。
Tab 优先补全，Shift-Tab 反向选择候选；没有候选时切页，也可点击页签或用 `/tasks` 切页。
仅 current 显示聊天输入区；tasks 与 cron 底部只保留状态提示，Tab / Shift-Tab 循环切页。
切页保留草稿与聊天滚动位置；Ctrl-Space 也可补全（↑↓ 选择），未登录仍可用 Tab 补本机名。
发送前，图片路径显示为 `[📷 文件名.png]`，发送仍保留原始路径；支持中文、引号或反斜杠转义的空格路径。
连续粘贴独立图片路径时自动补空格分隔；相邻引号引用也分别显示、移动和删除。
不按扩展名拆分单一路径（如 `/目录.png/图片.png`）；路径内容保持不变。
左右键跨过整张路径标签，Backspace / Delete 整张删除。剪贴板图片逐张显示为 `[📷 clipboard-1.png]` 等标签，
保留原始图片数据；清空文字后按 Backspace 逐张移除。标签随窄窗口换行。
发送后的用户消息（包括历史消息）也将图片路径显示为相同标签，不修改原文、真实路径或引用内容；
助手回复中的路径及剪贴板图片的历史计数保持原样，不增加缩略图。
任务页的列表、详情独立滚动，PageUp / PageDown 翻动列表。
详情的目标标题（含轮次）固定在顶部，所有折行一起吸顶；正文、Todos 与步骤在下方独立滚动，缩放时重新折行。
标题本身超过可用屏高时按视口裁切，不折叠标题；扩大窗口可显示更多标题行。
长目标正文默认收起，摘要随窗口高度调整，优先留出步骤及底部信息；点击底部「展开目标 / 收起目标」或按 `e` 查看全文、恢复摘要，切换任务默认收起。短目标保持原样。
列表、详情及 current 会话在内容溢出时显示竖向滚动条；滚轮按悬停区域滚动。

- `/task [@agent] 内容` 新建独立任务；房间默认交给 `rumi-bot`，私信交给当前对方。
  后台全局最多 3 项并行；仅同任务链、显式共享资源冲突或前置依赖未完成时等待，执行者相同、工作区相同或路径重叠本身不互斥。
  相似的新任务会并入同提出人、同执行者的未终态任务（排队/执行/暂停），追加为新增要求并提示「已并入 <task id>」；判不准不并。
  自动认不出时可手动指定：在任务里写「并入 <task id>」，执行者结果带该 `task_id` 即走显式合并：
  同一提出人、目标为房间内未结束任务时放行，本任务按完成收尾、不再续跑；目标已是本任务后代按成功处理；
  跨提出人、私信、已清空/停止/结束的任务或链数据成环仍拒绝。
  依赖／资源冲突项不阻塞独立任务，也不会把任务转交给无关的空闲执行者。
  待执行数量不设上限，持久化到 `log/queue.json`，重启恢复排队，出队重检冲突，不抢占。
  `/task --priority 0 --resource project-x @agent 内容` 设置优先级和共享资源标识；
  实际文件和共享设备等继续用 `--resource` 显式声明，例如 `file:/repo/src/lib.rs`、
  `device:fixture`；资源键去首尾空白、去重后按精确字符串互斥，不自动推测文件归属或父子路径，
  协作任务须使用一致的键。
  优先级固定三档：`P0 阻塞问题`、`P1 功能问题`、`P2 体验优化`；
  未显式指定时会按任务事项自动挂载，调度同档按提交顺序，冲突项等待但不挡住独立任务。
  列表显示 `#排队序号 Pn`（如 `#1 P0`），详情显示「优先级 Pn（事项分级）」及资源。
  `/task priority 完整任务id 0|1|2` 修改优先级（支持整数输入，按 P0/P1/P2 三档归一），
  `/task resources 完整任务id project-x,device-y` 更新资源（`-` 清空，执行中不可修改资源）。
  `/task pause|stop|resume|start|delete 完整任务id` 只控制指定任务；指代不明不执行。
  `cancelled` 任务不会自动续跑；用 `/task start 完整任务id`、`rumi task start ID`，
  或在 Tasks 中点击「重启」／按空格显式重启，保留原 ID、历史、验收及完成步骤，从未完成处接着做。
  旧执行尚未退出时拒绝重启；`resume` 不重启已取消任务，已删除任务不能重启。
  命令行同样支持 `rumi task update ID --priority 20 --resource project-x`，
  `rumi task list/show` 可读取持久化的优先级和资源。
  `/task --depends-on 完整前置任务id @agent 内容` 声明跨任务依赖，可重复指定多个；
  `/task depends_on 完整任务id 依赖id1,依赖id2` 更新，`-` 清空。
  命令行使用 `rumi task update ID --depends-on 前置id`（可重复）或 `--clear-depends-on`；
  未传依赖更新表示保留，空列表表示清空；旧协议、任务记录和队列默认无依赖。
  只接受可见的完整正式 task ID，不接受 job ID、无效引用、自依赖或间接循环；
  仅提出人可更新，执行中须先显式暂停并等执行者取消回执才能改资源或依赖，保存失败不留下半更新。
  所有前置任务整链完成、无待续派或活动 job 才放行；暂停、失败、取消、删除或记录缺失均不满足，
  等待不挡住其他独立任务。依赖随任务／队列落盘，重启、续跑保留，详情与 `rumi task show` 可查看。
- Tasks 列表按「待确认·卡住 → 待开始 → 运行中 → 暂停 → 已结束」展示；
  卡点在会话中仅显示「<任务标题> 待确认」系统记录，不生成助手对话气泡；原因与确认选项保留在任务详情。
  任务完成仅显示「<任务标题> 已完成」系统记录，替换该次执行的对话气泡；详细结果保留在任务记录，
  实时与历史回放一致，普通问答仍用对话展示，私信完成信息保留在原私信会话。
  `blocked` 任务优先置顶等待用户确认，组内沿用原排序；待执行任务仍按 Hub 的
  优先级排队顺序展示，其余任务保持原相对顺序。仅改变展示，不改变调度。
  尚未归入正式任务链的临时派发在排队／执行时显示 `[WIP] ` 标题前缀，不重复添加；
  形成正式任务后不再添加，普通对话结束后撤下；不改持久标题、协议或调度状态。
- `/chat [@agent] 内容` 走独立只读模型通道，执行长任务时也能讨论；
  不调用工具、不自动修改、恢复或验收任务。要影响原执行，须明确指定任务并操作，普通追问不再中断后台。
- `@rumi-bot` 使用独立前台槽，只回答与路由；执行需求转入共享三槽后台池。
  满载或与在途工作冲突时持久排队，不抢占；实际出队时重检执行者在线状态、任务链、前置依赖及显式资源冲突。
- `/task` 创建的任务不随 `/clear` 清除或中断。断线／Hub 重启后从任务账本恢复展示，
  不自动重放未知副作用；检查已有工作后手动继续。既有普通 `@` 与清空行为保持不变。
  暂停任务在详情步骤内显示具体原因：手动暂停注明操作者，断线和 Hub 重启分别说明；
  原因落盘，取消回执不覆盖，重新打开仍可见。旧记录缺原因时显示「原因未记录」，
  不沿用运行中进展；续跑后不再显示暂停进展，步骤和续跑游标保持不变。
- 会话 todos 由可选本地工具 `rumi_plan` 结构化上报：顶部显示当前步骤与完成比例，
  面板显示清单。不解析任意 SQL 或正文猜状态，不自动把清单完成当作任务验收。
  该工具同样遵守 `permissions.json`；使用工具白名单时需允许 `rumi_plan` 或 `rumi_*`。
  最新非空 `goal` 的首行作为任务标题，连续更新后列表与详情同步；仅更新步骤不改名。
  详情顶部不再显示 agent；标题与完整目标合并为置顶的「目标」，相同内容不重复。
  续派任务只更新展示标题，不覆盖原始需求、追加要求和验收。
  步骤统一承载摘要、实时进展和待决策，不另设重复的进展区。
  步骤序号至少占两字符，折行与正文对齐；不重复显示 `rumi-bot`，
  当前运行步骤的首条实时状态紧跟步骤文字，窄屏续行与步骤正文对齐；
  详细进展和暂停原因仍保留原层级。
  不显示起止时间，仅耗时超过 60 秒时显示秒数（如 `75 s`）。
  目标下方独立显示「Todos n/total」：`n` 为已勾选数，`total` 为显示条目总数；
  未验证为 `[ ]: `，有对应通过证据才为 `[x]: `。
  `rumi_plan.acceptance_result` 上报完整核对快照（`text` 为原验收项，
  `result` 为 `pass/fail/unverified`，`evidence` 为验证证据，`step` 可选关联步骤序号）；
  省略保留既有结果，空数组清除。步骤完成不会自动勾选；重做关联步骤或新一轮执行会清除旧验证。
  结果随任务记录持久化并实时推送，客户端重连从同一快照恢复。
  待决策绑定产生它的步骤；选项、输入与提交和问题保持同层缩进，换行对齐；提出人可用方向键、空格或自由输入回答。
  提交成功后题目、所选选项及输入固化为只读，不再显示选项控件或输入框；
  回答与续接待办、步骤决策同一快照落盘，刷新、重开、后续问题及计划更新均保留。
  相同提交可幂等重试，不允许改写已提交答案；旧数据缺步骤归属时按当前游标兼容。

任务复用 `log/jobs`，todo 快照存于 `log/plan/<job-id>.json`，不挤进聊天正文。
私信任务、结果和 todos 只向双方发送；仅发起人可操作任务。此任务面板仅实现桌面端。

迭代与验收分开：执行者仅在首轮 `RUMI_LOOP` 可声明 `"iteration":{"total":N}`（正整数）。
明确总数显示「第 i/N 轮（计划参考）」；总数一旦声明不可修改，续跑、交接和恢复均继承。
未声明则显示「第 i 轮」，不允许中途改为明确总数。轮数仅记录进度，不设硬上限；
超过旧预算或计划总数仍可继续、交接、技术恢复、回答确认和手动续跑，不代表业务验收成功。
未完成保留任务状态和最新 `checkpoint`，恢复时注入原检查点。暂停、断线中断的轮次恢复不额外计数。
旧预算字段兼容读取但不再拦截，已耗尽任务可由用户主动续跑，不批量恢复旧任务。
人工停止、超时和重复失败换路机制保留。cron 每次到点创建独立任务、从第 1 轮开始；
同一次触发按 `last_due` 去重，任务内部续跑不会新增 cron 运行记录。
需更新 Hub 与桌面客户端后生效；不会自动重启当前运行实例。

Hub 受理提交时同步将用户原话写入 `log/chat` 并回推各客户端，无须等 Copilot 首个事件。
同一次受理即在人名旁显示「执行者名 正在处理」的单条状态，执行者由路由动态解析；
排队时明确显示「排队中」，启动后依次由接通、冷启动（加载 MCP／索引）、运行、工具和计划步骤更新覆盖，
完成或失败以完整结果或错误替换同一处理区，不刷屏。重连补发当前状态；
过程不追加 `log/chat`，用户原话与终态仍持久留档。
同执行者、同文本及图片在 60 秒内已有运行中 job 时，保留本次原话并显示
「已有相同任务在处理（本句未派发）」，不静默重复派发、不自动合并到旧任务；
私信只在同一双方范围内检查和提示。相同提交 ID 的断线重发仍按既有幂等确认处理。

桌面对话区保留正常历史消息和终稿，未结束气泡不显示转圈或进行中提示行；
切换新对话后，旧任务继续运行，历史任务仍在 Tasks 查询。
Current 页在会话区与输入底栏之间固定显示一行任务池指示，左缘与人名对齐：
三个圆形槽以 `/` 分隔（如 `○/●/●`），仅 `○` 未运行、`●` 运行两态；工具等待仍属运行。
有槽位运行时，圆标后展示半圆旋转动画与当前动作，优先使用实时任务对应的最新进度；工具等待的安全工具名和已等待秒数保留。
该行是会话页唯一的主动态运行指示，不随会话滚动，不另设离屏人员 pinned 行。
本机发言入队后即在该行显示「发送中」，Hub 回音后隐藏发送反馈，不显示「等待处理」，
实际进度到达后原地衔接当前动作，前台问答至 WIP／正式任务形成期间也保持反馈；
仅有快照时不额外显示等待状态，但保留关联信息。对应问答结束或任务创建失败时清理反馈并保留结果／错误；
拒收或断线清理对应反馈，只有未确认的原文回填输入框，不把等待或前台处理伪装成后台运行槽位。
除此之外，无运行槽位时保持静态 `○/○/○`，不显示旋转或进行中文案，布局高度不变。
`g 待决 / p 进展` 与其他快捷操作合并在底部提示行，点击或原快捷键仍可打开；
任务页、待决清单、说明和进展抽屉共用底部提示的缩进、按键色与分隔样式。
排队状态在关联对话及 Tasks 页可见，排队与前台对话不占后台槽。
槽位来自 Hub 的实时调度快照，不从 agent 的 ready 状态或任务历史推断；
旧 Hub 未提供快照或连接断开时也显示 `○/○/○`，仅表示未观测到运行，不据此判断设备在线或调度槽空闲。
只显示当前正在做的事情（例如「检索 · templates」）；过长截断，不换行、不提示下一步。
`@`、`rumi send`、HTTP（含闭环）共用这条进度通道。面对面请求不再生成
`从 X 收到：开始处理：…`；`从 X 收到：…` 仅保留给 HTTP、send、agent 交接等外部来源通知。
工具阶段用 `Prog::Thinking` 更新当前动作，模型通过 `Prog::Note` 更新当前阶段或卡点；
后续工具事件覆盖当前状态。过程覆盖同一处理区，不追加会话，不做定时心跳。
读取/修改显示安全文件名，检索显示安全关键词，命令只显示已识别的程序/子命令，
其他工具显示工具名；不回显完整命令、绝对路径、描述、输出或隐藏推理。
无法安全提取关键词时保留动作类别，不猜测、不泄露敏感参数。
终稿替换处理区，保留每个 Job 的完整正文。`rumi-bot` 同任务链的回复复用 `│/└`
连接线，不受轮次或五分钟间隔限制；交错消息保持原顺序，仅连接同链的回复。
不同任务或无任务关联的回复独立展示，不按正文猜测话题；其他 agent 保持原有连发规则。
任务归属由 Hub 快照透传，实时与重连历史共用；旧 Hub 未提供完整链时只连接可确认的归属。
终态仍发送完整回答一次，不再追加 `Changes：路径；验证：结果` 尾行；
正文中已展示的变更与验证不重复堆在最后一段，以免重复拼接和误导阅读。
只有关联 `toolCallId` 且明确成功的文件工具写入才计入正文中的安全相对路径，
检查/测试命令必须有退出码才能确认结果，退出 0 不等于「全部测试通过」。
摘要最多列 6 个安全相对路径和 6 项验证结果。补丁完成事件提供的 `fileEdits` 也计入；
工作目录内的绝对路径转为相对路径，目录外路径及敏感路径不展示，允许 `.github/` 技能路径。
识别 Cargo 检查/测试、Node 语法检查和 npm 检查/测试命令，支持简单的 `cd 目录 &&` 前缀。
未提供结构化路径的 Shell 间接写入、未识别的检查命令不自动推断，验收由模型在正文如实补充；
未观测到时明确写「未记录」，不冒充无改动或已验证。
闭环控制行保持在最后，验收、继续、交接和卡点沿用原有 Job。
仅终稿和来源通知留在现有 `hist.json` / `log/chat`；过程仍留在运行留档中，不进入聊天历史。
桌面与 Android 都使用单行提示；私信沿用隔离路由，不向房间泄露任务。
框架会给旧数据目录的描述补充同一报告契约，无须覆盖现有角色文件。

协议依据：本机 Copilot CLI **1.0.105**（2026-10-29）实际 `-p --output-format json`：
`tool.execution_start` 提供 `toolCallId/toolName/arguments`，
`tool.execution_complete` 提供同一 ID、`success`，shell 另有 `shellExecution.exitCode`；
待办 SQL 也是这一组工具事件，不是假定存在 `todo.*`。
子代理沿用 `task/read_agent/write_agent` 的工具操作，不把派发成功冒充代理完成；
代理内的实际状态与阶段结论由模型的公开说明报告。未核实的专用事件一律不解析。
`assistant.message` 进度说明仍需后续工具确认会继续工作；草稿、推理、shell 输出不进入会话。

完整长任务链路（需 Node.js，无付费模型、不影响当前服务）：

```sh
cargo test --lib client::tui::reporting_tests
cargo test --lib copilot::tests
cargo test --workspace milestone
```

这些集成测试启动独立端口的 hub 和项目内假 Copilot 进程，实际经过 headless RPC、
`drive`、`ClientMsg::Prog`、TCP 房间；同一长任务覆盖 @ 路由、真实 send 入口和 HTTP loop。
假进程读取输入、写入 `result.js`、实际运行 `node --check`；
收到真实进度与后续计划后才放行终态，校验完整多行结果、真实 Changes、过程与历史隔离。
另覆盖短闲聊、快速工具任务和长私信不外泄。测试文件在项目内自动清理，不影响当前服务。

### 卡点选择

技术障碍先排查并尝试替代路径；已有授权且范围内的修复、已挂载 agent 交接不重复询问。
确需人决定时，先说明具体卡点与取舍，再依据已有信息给出 2–3 个编号方案，
标明推荐及依据，每项包含执行者、动作、代价或风险和验收方式；仅有一条可行路径时不凑数。
用户可回复编号或填写其他方案。编号上下文不明确时先回查记录，不猜测、不把推荐当授权，
收到选择后仍须完成原任务验收。缺必要信息则问具体缺项，不编造候选方案。
这是参考 Copilot CLI 选择式问询的**聊天交互**，尚未接入原生 `ask_user` 或方向键选择菜单。
结构化词条问题（`title`、选项 `cost`、`default_option`、`explanations`）
在终端正文中显示选项与独立的全角括号代价；只有词条本身可点击。
输入框上沿常显待决数；`Tab` / `Shift-Tab` 聚焦并显示回复对象，`Enter`
提交绑定任务、问题及版本的选择，`→` 打开选项说明，旧问题置灰且不提交。
窄屏按显示宽度折行，鼠标命中与焦点共用词条边界，不包含括号代价。
说明从底部抽屉展开，不发聊天消息；抽屉内 `Tab` / `Enter` 或鼠标可查看相关位置，
`↑` / `↓`、滚轮滚动，`Esc` 逐层返回，最多两层。文件与命令只预览、不读取或执行。
终端同时写出带任务、问题、版本的 OSC 8 URI；应用内单击与键盘导航不依赖
终端的超链接支持。macOS/Linux 的 `rumi open 'rumi://term/v1/…'` 将外部链接
交回产生该链接的 TUI 窗口，复用同一回复校验和回显，不直接向 Hub 提交。
每个窗口使用独立的本机私有套接字；来源退出、绑定失效或说明已切换时明确拒绝，
不猜测其他窗口，也不自动重放结果未知的点击。窗口正常退出时清理入口。
修饰键点击仍需用户手动配置系统 URL handler，将完整 URI 作为一个参数交给
`rumi open`（不经过 shell 拼接）；本程序不自动注册、安装或重启任何实例。
未配置时可继续应用内单击与键盘操作；OSC 8 输出及隔离转发测试不等于外部终端实机验收。
上述仅为第一阶段；并发排队、待决清单、二次确认、撤回与自动重试不在本阶段。
契约由框架给所有 agent 的房间、私信任务补充，已有自定义 `LOOP` 和旧角色文件同样生效，
不覆盖职责文件；代码更新需运行实例重载后生效。

The project [agents/rumi.md](agents/rumi.md) is the single source for rumi's
definition. `AGENTS.md` contains project-wide rules and references that definition,
not another copy. The hub and client read `agents/rumi.md` in the data directory
(`~/.rumi` by default); link that entry to the project file to reuse the same
definition for engineering and conversation. Project `.rumi` and `~/.rumi` are
different data directories, not different definitions.

On macOS/Linux, from the project root, create an entry only when none exists:

```sh
mkdir -p ~/.rumi/agents
ln -s "$PWD/agents/rumi.md" ~/.rumi/agents/rumi.md
# For --data .rumi instead:
mkdir -p .rumi/agents
ln -s ../../agents/rumi.md .rumi/agents/rumi.md
```

For an existing regular file, first merge its unique rules into the project
definition and preserve a recovery copy before replacing the entry with a link.
Do not overwrite an existing custom file or link. On Windows use a file symbolic
link (which may require Developer Mode or elevated privileges). Initialization
preserves existing links. Without an entry, standalone installations still seed
the embedded default; that is a compatibility fallback, not project single-source
setup. Both loaders follow the link on each read, so editing the project file
changes the next job without rebuilding or restarting the TUI/hub. Move or repair
the link if the project moves; unreadable required descriptions fail explicitly.
Its `ROOM_TOOLS`,
`ROOM_ONLY`, `STEER`, and `CONTEXT` sections hold the
behavior prompts; code only selects modes and assembles context. Templates use
`{asker}` and `{prior}` where applicable. Missing or empty required
sections fail the job explicitly. A legacy nonempty `intent.txt` is migrated
into `INTENT` when a standalone description is first created; merge that custom
section before linking. Later changes belong in the project's `agents/rumi.md`,
not `intent.txt`. The filename is retained for compatibility.
`ROOM_TOOLS`, `ROOM_ONLY`, `STEER`, and `CONTEXT` drive `rumi-bot`; old
`RUMI_CHAT` and `CLASSIFY` sections in existing files are ignored.
`DISPATCH` holds rumi-bot's collaboration policy: decide whether to answer or
explicitly hand off, avoid duplicate full answers, and keep responding to follow-up
questions. Older descriptions without this section use the built-in policy;
custom descriptions are not overwritten. With a local model configured, the
Rust hub can first select one matching expert for an unaddressed room request;
rumi retains ambiguous dispatch and task coordination. Explicit requests and
handoffs keep their existing routes; agents never compete on the same message.

Included on every such prompt:

- **身份** — role text (tools or chat-only). Room and DM prompts also name the channel.
- **房间最近** — settled lines already attached to the job, at most 8, each clipped. This is the room as workbench memory. After `/clear` the hub attaches none, and this section is left out. `log/chat` is not read back to fill it.
- **上一轮** — one line from the previous archived turn (who, and a short ask). Not the turn file, and not a path list.

`/compact` compresses the current room or DM context using the initiating desktop's
model, without tools. It drops irrelevant small talk, normalizes and groups tasks
with matching goals, scope, and acceptance criteria, then produces a summary
without a fixed length limit, compression deadline, or strict JSON requirement.
The summary is injected without clipping. Pending work, distinct states,
constraints, decisions, and verification evidence take priority. Grouping changes only the summary, not
the actual task records. Chat display and archives remain unchanged.

The summary replaces covered history in subsequent prompts, alongside up to eight
new settled lines. Automatic previous-turn summaries are suppressed; explicitly
requesting logs still works. Summaries persist in `hist.json`, separately for the
room and each DM. New messages during compression remain outside the snapshot;
failed compression leaves the old context intact. `/clear` also drops that
column's summary and invalidates pending compression.

Included only when the user message contains 日志 or 留档:

- **上一轮摘录** — head and tail of that previous turn, clipped, with a reminder not to write out secrets.

Referring to 上一轮 alone keeps the summary, without adding the raw excerpt.

Not pasted in: the whole of `log/chat`, older turns, and full run events. Those stay on disk under `log/`. Foreground conversation cannot cancel or redirect background work.

Turn files use `log/t/<20-digit Unix milliseconds>-<job-id>`, so filename
sorting follows time and simultaneous jobs do not collide. Reopening a job
appends to its original file. Existing ID-only files remain readable and are
not renamed; `log/chat`, `log/index`, and `log/jobs` keep their names.

A mounted agent with `--context` also gets that file as a **角色** section in front of its own prompts. The room, `/agent` listing, and the turn log record the path (or “有上下文”), not the file body.

A frame is a 4-byte little-endian length prefix plus one JSON object tagged with `t` (`ClientMsg`, `ServerMsg`, `Hist`, `Phase`, `Scope`).

## Custom tools

Local tools are registered in `src/agent/tools/` and advertised on `session.create` (`tools`). The Copilot CLI stays unchanged. When it asks the client to run a tool (`external_tool.requested`, or the older `tool.call`), rumi runs the registered handler and answers with `session.tools.handlePendingToolCall` (v2: the `tool.call` result).

`rumi_echo` is the demo. `rumi_tailscale` is the built-in tailnet bridge: `action=status` lists current devices, and `action=ssh` runs a command on a target device with `tailscale ssh`. GitHub, Teambition, and DingTalk bridges register on this same hook later; they are not in this tree.

For SSH, pass `{"action":"ssh","target":"user-x@host-a","command":"uname -s"}`.
Every SSH call reads `tailscale status --json` and matches only its `Peer` list,
including offline peers. HostName and MagicDNS match case-insensitive prefixes,
ignoring trailing dots and `.local`; Tailscale IPs match exactly (IPv4 or IPv6).
There must be exactly one matching peer, even if one of several matches is exact.
Missing or ambiguous targets fail with candidate details; there is no guessed
host or OS hostname lookup. SSH uses the matched peer's Tailscale IP, or MagicDNS
if no valid IP is available.

The SSH user comes only from explicit `user@host`, or an optional
`~/.rumi/tailscale.json` file (always under HOME, independent of `--data` /
`RUMI_DATA`). Create it yourself; rumi never writes or seeds it:

```json
{
  "ssh_users": {
    "host-a.tail.test": "user-x",
    "host-b": "user-y"
  }
}
```

Config keys must match a peer's full HostName, MagicDNS, or IP, not a prefix;
name comparison ignores case, trailing dots and `.local`. Conflicting aliases,
invalid usernames, malformed JSON and unreadable files fail explicitly.
Explicit users bypass the config. Missing users fail with supported target
syntax; neither the local OS username nor the status owner is an SSH fallback.
Keep this personal config out of Git (`.rumi/` is ignored in this repository).

Errors distinguish `target_resolution_failed`, `target_ambiguous`,
`ssh_user_required`, `config_error`, `ssh_user_denied`,
`tailscale_check_required`, `network_unreachable`, `tailscale_status_failed`,
and other `ssh_failed` errors. Check authorization errors include the complete
original stderr: open its authorization URL in a browser once, then retry.
Unknown SSH failures retain exit code and stderr rather than guessing a cause.
To verify manually, list peers with `action=status` and `include_offline=true`,
then run `uname -s` against an explicit fictional-example-style `user@host`
replaced with your real peer/user. Try an ambiguous prefix, an unknown host,
and a host without a configured user: all must fail before SSH. With explicit
user omitted, the config above should select the corresponding user. A denied
user, a peer requiring check, and an unreachable peer should report their
respective categories without trying another user.
Already running hub/TUI processes are not restarted or hot-patched.

Every call goes through `PermissionPolicy` (`src/agent/perm.rs`): the data directory's `permissions.json`, the same allowlist as Copilot tool approvals. No file means allow-all. A name or wildcard in `allow` (for example `rumi_echo` or `rumi_*`) is what puts that tool on `session.create`.

### Add a tool

1. Add `src/agent/tools/<name>.rs` with a type that implements `Tool`: `name`, `description`, a JSON Schema `parameters`, and `call`.
2. In `src/agent/tools/mod.rs`, add `mod <name>;` and `reg.register(...);` inside `builtin()`.
3. Name it `rumi_<name>` so it does not collide with a Copilot built-in. Only ASCII letters, digits, `_`, and `-`; a `.` fails `session.create`.
4. Run `cargo test --workspace`. Cover `call`, and the `external_tool.requested` path when the arguments are easy to get wrong.

`call` runs on the client when the model invokes the tool. Keep it short; `rumi_echo` is the pattern (read arguments, return a string or an error). `builtin()` is the only registration list. A tool the current policy does not `allow` is omitted from `session.create` and is not executed.

## Desktop

```sh
cargo build --release
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret
```

On the Mac that should run Copilot and apply edits, join with `--edit` (the default):

```sh
rumi --host 127.0.0.1 --port 8787 --token secret --edit
```

In the TUI, `/reload` restarts the local hub and the current TUI using the
installed binary, without compiling. It preserves the hub's bind address,
TCP/HTTP ports, token, and data directory, and the TUI's command-line options.
Other clients disconnect and reconnect; running jobs are interrupted.
Remote hubs are not restarted. `/restart` restarts only the current TUI;
`/update` builds, atomically installs to the resolved PATH/current binary
location, then restarts the local hub and TUI (as with `/reload`, running jobs
are interrupted). If hub reload fails, the TUI still restarts and the failure
is logged. `/reload` is also available in Ctrl-Space completion and `/help`.

Connecting or reconnecting with a newer local binary never replaces a running
hub, even when it is idle. A same-installation build mismatch only shows a
manual-update notice; no live task-count query is needed. Starting a missing
local hub is unchanged. Task completion, builds, tests, and acceptance checks
must not restart the hub or TUI, including through scripts. The user must
explicitly request `/reload`, `/restart`, or `/update`.

`rumi send` does not join the room. It posts one system line and starts a job on an online agent. The default source is `Grok Bot` (`--from`); that label is not a peer. The room shows `从 Grok Bot 收到：…` (long text is truncated; the job keeps the full task). The dispatcher never appears in presence and never writes enter/leave.

For room and private Assign dispatches, `rumi-bot` (including `rumi` / `copilot` aliases) receives edit permission only when `--from` is in the hub's existing local editors list. Other sources and non-rumi runners keep edit disabled; the notification label is unchanged.

By default the dispatch stays in a closed loop (`--no-loop` turns it off). Rounds track progress without a hard cap; `--loop-max` is deprecated and returns a migration error asking you to remove it. Legacy wire and stored budget fields remain readable but no longer limit execution. After each Copilot turn the hub reads a `RUMI_LOOP` decision and either continues the same chain, hands the task to another mounted agent, accepts it, or stops with a blocker. Manual stop, timeouts, and switching paths after repeated failures remain in place. `rumi send` waits for accept, handoff, or blocked instead of the first `done`.

### Several named agents

One room stays the entry. Work fans out by agent name: `@coder` in the room, or `rumi send --to coder`. Each name is its own `copilot` process on the desktop that mounted it.

An agent's completed room reply beginning with `@name` also sends the remaining
text as a job to that agent. The original reply stays in the room; the new job
uses the speaking agent's name as its source. Only the leading address routes:
mentions inside prose, streaming updates, errors, and DMs do not. Relays do not
grant editing permission. An unavailable mounted target or a repeated agent in the same
relay chain produces a room notice instead of silently dropping work or looping.

Inside the TUI on that machine:

```text
/agent coder
/agent scribe
/agent max-restaurant --cwd ~/Documents/GitHub/max-restaurant --context ~/.rumi/agents/max-restaurant.md
/agent
```

`--cwd` and `--context` are optional. `~` expands to the home directory. The directory must exist and be a folder; the context path must be an existing file. Both are stored on the mount in `agents.json` and survive disconnect and a hub restart. An old row with only `name` and `owner` (such as `max-bridge`) keeps working. Omitting the flags on a later `/agent name` does not clear a saved place.

The copilot process for that name starts in `--cwd` (session `workingDirectory` is the same path). The context file is prepended to that agent's prompts only. `/agent` with no name lists the directory and whether a context file is set. The file body is not written into the room.

`/agent` with no name lists every backend:

| 状态 | 含义 |
| --- | --- |
| 就绪 | The process is up. `@name` and Assign land on it. |
| 在线 | The owner is connected. The process is still starting, or it has exited and will be started for the next task. Work still routes to that machine. |
| 已挂 | The name is saved in `agents.json`, but the owner is away. `@name` and Assign do not run. |

Mounts survive disconnect and a hub restart. A name counts only when `agents.json` has that `{name, owner}` row and `agents/{name}.md` has a body. The markdown is the duty and is sent with the job. Missing either side is not that agent; the json row is still the mount. `/agent -coder` removes one. Saying “建一个叫 coder 的 agent” to rumi mounts it the same way. Up to 8 names per client.

rumi-bot also has a mount row and description and appears in `/agent`. Its mount
follows the editing workspace automatically; it cannot be manually mounted or
removed and does not consume one of the eight custom-agent slots. It keeps the
workspace's independent conversation lane, shared background task pool, and editing
permissions. Existing `rumi` mount rows migrate to `rumi-bot`.
`rumi send --to rumi-bot` (also `--to rumi` or `--to copilot`) uses that same pool, not a separate plain-chat
backend. The hub sends its description with each rumi job, so remote execution
uses the hub's current description too. Runner choices list the canonical
`rumi-bot` target once, not its aliases.

A dead process is noticed without waiting on the next stdout EOF. The next task starts a fresh process for that name only. Warming several names at reconnect does not queue them behind one shared lock.

`rumi send` with no `--to` uses the names that can take a job. A saved name whose owner is away is left out while another backend is up. If the only listed name is away, the hub answers that the owner is away.
The choices include `rumi-bot` when reachable; `--to` is resolved by the hub (including `rumi` / `copilot` aliases), while `--from` remains a notification label, not a room Join name.

```sh
rumi send --to mac "修一下登录"
```

### HTTP

`rumi serve --http-port 8788` listens on **127.0.0.1:8788** only. `POST /assign` opens a silent hub client and sends `Assign`, the same path as `rumi send`: one system line `从 HTTP 收到：…`, the full task on the job, and no dispatcher enter or leave.

```sh
curl -sS -H 'Authorization: Bearer secret' \
  -H 'Content-Type: application/json' \
  -d '{"text":"修一下登录","runner":"mac"}' \
  http://127.0.0.1:8788/assign
```

`X-Rumi-Token: secret` and `?token=secret` are accepted too. The token is the hub `--token`. If that token is empty, the HTTP routes do not require one.

`from` defaults to `HTTP`. `runner` picks the agent. `to` is a DM peer instead of the room. `wait` defaults to false and returns **202** (`status: accepted`) with `job_id` when the runner has already reported progress. `{"wait":true}` blocks until the job is done (**200**, `status: done`), failed (**409**), or the 600s timeout (**504**). `{"loop":true}` keeps waiting through continue turns until the chain is accepted, handed off, or blocked. Errors are Chinese JSON (`error`).

`POST /webhook` maps `text`, `message`, `content`, a JSON string, or plain text into the same dispatch. Omitted `from` is `Webhook`.

## Jobs

`rumi jobs` lists recent dispatches from the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`). `rumi jobs ID` shows one job. `rumi log` is the same command.

The hub appends a snapshot to `log/jobs` when a job is queued, starts, finishes, or is cleared. `log/chat` and `hist.json` are left as they are. `hist.json` only keeps the latest room and DM lines and does not store the task text on the job, so the index is the record you query. A finished job that predates the index still shows up when `hist.json` has its progress entry.

```sh
rumi jobs
rumi jobs --limit 5
rumi jobs 19a3c-1
rumi jobs --data ~/.rumi
```

Each row is the id, from, runner, kind, phase (`queued`, `inflight`, `done`, `error`, `cleared`, and for the loop `continue`, `handoff`, `accepted`, `blocked`), a short snippet of the task, and created/updated timestamps. The id may be a unique prefix. `rumi jobs ID` also prints the stored task and result, plus the parent id and iteration when the job is part of a chain.

A finished Copilot turn is not acceptance. The built-in prompt asks for one machine-readable line:

```text
RUMI_LOOP {"decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
```

The hub appends the next stage to `log/jobs`. `continue` opens another job on the same chain. `handoff` opens a job on another mounted agent and posts `从 X 收到：…`. `accepted` closes the chain. `blocked` stops and tells the room why. With the loop enabled, a failure or an answer that still looks unfinished continues until the cap, then blocks. Room `@` jobs use the same review. HTTP assign stays one shot unless the body sets `"loop": true` or the answer itself carries a decision. `rumi send` enables the loop unless `--no-loop` is set.

Automatic continuations keep the original goal separately from the current step,
including across handoffs, instead of nesting earlier continuation prompts.
A `continue` decision may include
`"checkpoint":{"acceptance":"one verifiable next-turn condition","verified":["..."],"pending":["..."],"evidence":["..."]}`.
The optional acceptance condition is capped at 240 characters. The next turn
receives relevant progress sections (up to six entries of 240 characters each)
and the next step; agents without a checkpoint retain the
bounded previous-result excerpt. Checkpoints do not grant authorization or
replace acceptance against the original goal. Passing a slice does not accept
the whole task: unfinished work continues or hands off with its evidence.

Normal Copilot turns bound each create/send RPC to 20 seconds, model waiting
between tool batches to 24 hours, and each individual tool to 24 hours.
Streaming fragments, heartbeats, and completion of another parallel tool do not
extend a deadline. Timeouts stop waiting, request abort of that session only,
and return a blocked result rather than automatically retrying the operation.
Abort and cleanup requests each have a two-second bound; abort failure is reported.
An external tool's side effects may remain uncertain even after abort, so results
must be checked before any replay. The shared engine and other sessions are not
killed. Explicit stop retains its existing semantics. `/compact` keeps unlimited
model waiting; its control-plane RPCs remain bounded.

Turn logs add a numeric `timing` section: `preflight_ms` (engine startup/queueing),
`setup_ms`, `model_wait_ms`, `tool_wait_ms`, nullable `first_tool_result_ms`,
and nullable `first_text_ms` (first nonempty model answer, not reasoning/status).
`response_ms` ends when the model result is ready; `total_ms` includes startup,
queueing and session cleanup before returning the complete reply to the client.
These are runner timings, not client-network/rendering measurements.
`kind`, `prompt_bytes`, `success`, `model_calls`, `tool_calls`, reported `model`, `input_tokens` and
`cache_read_tokens` help compare lanes and cache use. Parallel tools count as wall-clock waiting, not summed tool durations;
the first tool result is an observation, not proof of business acceptance.

Desktop rumi-bot uses a conservative local conversation lane: unambiguous
greetings, and self-contained thanks/small talk without task candidates, use the
same configured model with low reasoning and no tools. Replies are generated,
not canned greetings. Rules run first; an optional local model can supplement
standalone conversation detection as described below. This lane carries
identity and recent conversation, omits task/agent inventories and archive
lookups, removes coding instructions, and retains the SDK safety section.
Unknown messages, numbered choices, “继续”, “好了没”, linked chains, running-turn
follow-ups, reviews, images and explicitly addressed workers stay on the task
path. Ambiguous acknowledgements do not select or accept a task. The conversation
lane cannot emit task associations or dispatch decisions, even if the model
returns them. No-tool permissions are enforced in the session, not just prose.

Identity and contracts move to a stable system prefix; history, task state and
current input remain turn data, including when a mounted agent has a role file.
Task sessions retain the configured reasoning effort.
Their SDK tool-efficiency section prioritizes batching deterministic steps,
reusing verified collectors, bounded condition waits and propagating script
failures, without removing safety instructions or changing permissions.
Read-only/no-tool requests and compaction retain their configured reasoning.
Execution processes request native deferred tool
discovery via the CLI's `TOOL_SEARCH` feature flag; availability still depends on
the installed CLI/model and upstream feature assignment. Permission policy is
unchanged. Processes remain pooled, but sessions stay isolated per turn; this
change does not claim session/MCP connection reuse or a three-second SLA.

An optional `agent-models.json` in the data directory selects a model for each
named tool-enabled worker, for example `{"max-restaurant":"gpt-6-luna"}`.
The map is read on each turn. Unlisted workers, the coordinator, editor,
reviews, conversation and compaction retain the CLI model. Model selection
does not change reasoning effort, permissions or acceptance requirements.
Malformed configuration and unavailable models fail explicitly; there is no
silent model fallback.

Run `cargo test --lib copilot::tests::live_chat_latency -- --ignored --exact --nocapture`
for an explicit 40-request comparison (20 per lane, same reported model).
It compares synthetic greetings outside the repository, reports startup separately
and P95 first-text/result/complete-return timings, and fails on tools or model
mismatch. The latency target remains P95 ≤ 3 seconds, not merely an earlier spinner.

#### Optional local intent model

Install Ollama (`brew install ollama` on macOS), start a loopback-only server
with cloud models disabled, then pull the model in another terminal:

```sh
OLLAMA_HOST=127.0.0.1:11434 OLLAMA_NO_CLOUD=1 OLLAMA_KEEP_ALIVE=30m ollama serve
OLLAMA_HOST=127.0.0.1:11434 ollama pull qwen3:4b
```

Add `local-intent.json` to the Rumi data directory:

```json
{"model":"qwen3:4b","address":"127.0.0.1:11434","timeout_ms":1500}
```

The file is optional and read for each eligible turn. Only literal loopback
addresses are allowed; proxies, redirects and cloud model names are disabled.
For the conversation classifier, only the current user message (at most 512 characters), fixed instructions and
fixed classification examples go to the classifier, not history, task state,
role files or tools. It runs without thinking and produces
strict JSON: `chat`, `task`, `progress` or `unclear`. Only `chat` can enter the
existing no-tool lane; every other result keeps the original task/cloud path.
This does not replace the answer model, planner, execution model or control
steering, and cannot grant tools, stop work, associate or accept tasks.

Existing task candidates/links, compacted task context, running-turn follow-ups,
reviews, images and named workers bypass the model. Deterministic greetings and
controls do not wait for inference. Concurrent classifications do not queue.
Unavailable/busy service, invalid configuration/output and timeouts preserve
the original route and report the reason in `error.log` and the turn's `intent`
section, without copying the message or raw model output. The timeout covers
the HTTP response and must be 100–5000 ms. Cold loading can exceed the default
budget and safely fall back; models remain loaded for 30 minutes after use.
Keep the server running; it is not automatically started by Rumi.

Run `cargo test --lib agent::local_intent::tests::live_chinese_routing -- --ignored --exact --nocapture`
for 20 real Chinese routing cases, including operations, follow-ups and prompt
injection. It warms the model separately, then reports classifier P50/P95 under
the configured deadline. These timings do not include cloud reply generation
or task execution.
On the development machine (24 GB Apple Silicon, Ollama 0.40.13, Qwen3 4B Q4_K_M),
all 20 routing cases passed with warm P50 654 ms, P95 845 ms and max 908 ms
using the shared 4096-token context.
This checks chat versus the original route, not perfect four-class accuracy or
a universal latency guarantee; control decisions never use these labels.

The hub also uses the same configuration for **local agent selection** before
rumi dispatch. Unaddressed desktop room requests can go directly to one reachable
agent with a nonempty `agents/{name}.md`; unmounted/offline agents without an
execution host are not candidates. The selector receives only the current text,
candidate names and short role excerpts (the first 240 characters of `## 角色`,
or the description head when that section is absent), plus fixed examples.
No conversation history, private messages, task records, context files or tools
are sent. The output is a strict, range-checked candidate ID, not rewritten task
text, a tool call or a permission grant.

A unique role match bypasses the rumi assignment turn and uses normal worker
execution, queueing, sender identity and acceptance/review rules. General chat,
unmatched/ambiguous requests, multi-agent work and explicit model uncertainty
go to rumi. Malformed results, unavailable/busy service or the configured timeout
also return to rumi, with errors in `error.log`. There are at most eight
candidates; larger rosters and messages over 512 characters bypass selection.
Explicit `@agent`/`@rumi`, private messages, images, control messages, mounting
requests, existing task candidates, running work for the sender and compacted
room context preserve the original route rather than guessing task associations.
The hub mutex is released during inference; role/host/task changes invalidate
the selection, and `/clear` cancels a pending selection instead of reviving it.

Run `cargo test --lib agent::local_intent::tests::live_agent_routing -- --ignored --exact --nocapture`
with the `max-bridge` and `max-restaurant` role files to reproduce the live
selection check. On the same machine, all 13 cases passed: six expert matches
and seven rumi fallbacks, warm P50 473 ms and P95/max 511 ms. This is a finite
sample, not a guarantee of perfect routing. This feature runs in the **hub**:
after building, an idle-time `/reload` is needed for an existing local hub;
`/restart` alone only replaces the TUI. Reload interrupts running tasks, so
do not use it while work must be preserved.

Run `cargo test --lib copilot::tests::live_execution_latency -- --ignored --exact --nocapture`
for eight real read-only tasks (four per lane, alternating order). It compares
the previous execution profile with the optimized profile on the same reported
model, checks valid JSON totals and detection of an invalid fixture, and reports
mean/median latency plus model/tool call counts. This synthetic check is not a
browser end-to-end benchmark or a latency guarantee.
Set `RUMI_BENCH_MODEL` to compare a candidate execution model instead of requiring
the same model in both lanes; the test checks the reported candidate model ID.

Engine startup failures add `preflight` (`stage:"startup"`, `elapsed_ms`,
`task_sent:false`) and `error` sections before any model input is sent.
They remain errors, without business-loop continuation or interpreting error text
as model decisions. Ordinary questions do not become pending tasks; existing tasks
remain unaccepted and their failure is still returned to the coordinator.

Jobs also show a `task` kind for work that needs delivery and acceptance.
An agent can mark it with `"kind":"task"` in its `RUMI_LOOP` object;
continue, handoff, and blocked decisions mark it automatically. Ordinary
accepted questions are not added to the pending task list.

Bare desktop room input uses local expert selection when eligible and configured,
otherwise rumi-bot; `@agent` goes directly to that agent.
Both receive the original sender's room task state and available agents. The model
links a follow-up by adding an exact `"task_id":"..."` to its `RUMI_LOOP` object;
the hub validates ownership and scope instead of picking the newest task.
Unlinked task candidates carry `detail:false`, with goal/step summaries of up to
160 characters and result summaries of up to 240. The linked chain retains full
stored details, including its latest blocked/done/error source across continuation
wrappers. To obtain full candidate evidence, associate its exact `task_id` and
continue; the hub supplies details on the next turn, including to remote runners.
When the archive is locally accessible, `rumi jobs show ID` is another option.
Do not interpret a clipped choice or claim acceptance from a summary.
Available-agent duties are capped at 600 characters;
the selected agent's own role is still loaded separately. Archives are not rewritten.
Ambiguous updates require clarification. Other agents are not automatically awakened.
For blocked tasks, the stored result keeps both the latest blocker and the preceding
answer, including numbered choices, within the existing result budget. A short
blocked snapshot no longer replaces those choices; older append-only records also
benefit when read, without rewriting the archive.
Status-only questions about an already queued or running worker finish as ordinary
answers, without linking or accepting that task. The worker keeps running and its
result returns as an event; observers should not spend continuation rounds polling it.
Greetings do not trigger historical lookups or resume old tasks. Recent small talk,
idle agents or an empty task list alone do not prove that no unfinished work exists.

An agent's task result returns to rumi-bot as a targeted, persisted event. Rumi's
`DISPATCH` and `REVIEW` policies decide whether to continue, hand off, clarify, or
accept against the original goal. It can dispatch the same agent again on a new
round. Results are data, not new user instructions or authorization. A review
with only a `done` decision is silent, avoiding a second copy of the agent's answer.
Ordinary questions and DMs do not trigger result reviews.
Pending events survive disconnection and hub restart, resume when rumi is online,
and are removed by room `/clear`; completed reviews are not replayed.
Loop-enabled CLI/HTTP dispatches retain their existing unfinished-task lookup;
one-shot dispatches and DMs retain their existing behavior.
Clearing the room also marks its pending tasks as cleared, so later messages
cannot silently restore a cleared conversation. Private task records are unchanged.

```
id  来源  runner  类型  阶段  时间  摘要
19a3c-1  Grok Bot  mac  task  accepted  10-26 15:04  修一下登录
```

### Multiline input

In the TUI chat input, **Shift+Enter** inserts a newline at the cursor without
sending the draft, including any attached images. **Enter** keeps its existing
completion and send behavior.

The terminal must report Shift+Enter separately from Enter (for example, through
the enhanced keyboard protocol). If it sends the same event for both keys, the
TUI cannot distinguish them and the usual Enter behavior applies.

### Paste images

Copy an image or screenshot to the system clipboard, focus the TUI input, and press
**Ctrl+V**. Press **Enter** to send it to the model, optionally with a question.
You can paste multiple images before sending. There is no image preview: the
input only shows the pending image count. With an empty text input, **Backspace**
removes the last image. Ctrl+V also pastes ordinary clipboard text.

Image messages follow the usual routing: the room defaults to `@rumi-bot`;
`@rumi` and `@copilot` are aliases, `@name` selects another agent, and a DM sends the images to the peer's
model. An image without a question asks the model to describe its contents.
The selected model must support image input.

On macOS, **Cmd+V** also works when the terminal forwards the key or sends a
bracketed paste event. An empty paste event triggers a system clipboard read,
so a screenshot can be attached even when the terminal supplies no text.
If your terminal sends neither a key nor a paste event for clipboard images,
map Cmd+V to send Ctrl+V (byte `0x16`). For example, in iTerm2, add a Cmd+V key
mapping with **Send Hex Codes** set to `0x16`.

Clipboard images are encoded as PNG. Each message can contain up to **10 MiB**
of PNG data in total; oversized images are rejected with an explicit message.
Image data is sent as Copilot `blob` attachments only to the executing desktop,
not broadcast to the room or saved in chat history. History contains the text and
image count, so old images cannot be reopened or reattached from history.
Images use the existing plain TCP connection; use a trusted network.

Upgrade the hub and executing desktop together for image support. The protocol's
frame limit is now **16 MiB** to allow for Base64 encoding and message metadata;
text-only message formats remain unchanged.

## Tool permissions

The desktop answers every Copilot tool approval (`permission.request` and `permission.requested`). There is no `--allow-all` on the Copilot process.

With no `permissions.json`, rumi still approves each request once (`approve-once`), which is the previous behavior. To keep an always-on desktop from running every tool, put an allowlist in the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`):

```json
{
  "allow": ["read", "view", "grep", "shell"]
}
```

The file is read again on each request. Delete it to go back to allow-all.

Rules:

- Names are case-insensitive. `*` is a wildcard (`mcp/*`, `mcp/github/*`, `*`).
- A missing file allows every tool. `"allow": []` denies every tool.
- A file that is empty, not JSON, or the wrong shape denies every tool until it is fixed. A typo does not fall open.
- Matching uses the permission kind and the tool name. Kinds are `shell`, `write`, `read`, `mcp`, `url`, `memory`, `custom-tool`, and `hook`.
- These names are the same gate: `shell` and `bash`; `write` and `edit`; `read` and `view`.
- `shell` or `bash` allows every command. The file does not look at the command text.
- MCP tools also match `server/tool` and `mcp/server/tool`.

A denial is sent straight back to Copilot as `reject` with a Chinese reason, and the job ends with that reason instead of waiting on the approval. The room and `rumi send` show the same line, and it is appended to `error.log`. For example: `已拒绝 shell：不在 permissions.json 允许名单里`. A broken file says `permissions.json 读不了`.

## Phone

A Pixel (or any Android phone) on the same LAN can join as chat-only: `agent = false`, `editor = false`. It does not run Copilot. See [mobile/android/README.md](mobile/android/README.md).

The installable APK is built by the **Android APK** GitHub Actions workflow. After a green run, download it from that run’s **Artifacts** section (`rumi-apk` → `rumi.apk`). Details, including how to add `SIGNING_*` secrets, are in the Android README.

## Several devices

The same name can be online more than once. `Join` takes an optional `device` label (`MacBook`, `Pixel`) and `client_kind` (`desktop`, `phone`, or omitted for unknown). Presence shows those as 桌面, 手机, or 未知. The desktop client sends `desktop` and stores the label in the data directory (`device`, next to the chat log). `Join::chat` in `rumi-core` is a phone; set `device` to something stable.

A reconnect with the same name and the same label replaces the old socket. The room does not get a second "进入", and dispatch still targets that name. A different label is a second live client. An empty label cannot be matched, so another join of that name is still rejected with 名字已被占用. The label is a display hint, not a login: deleting the file or changing it looks like a new device, and it does not prove who is connecting. `rumi send` ignores the fields and stays out of presence. Jobs still run on the seat that joined with `agent` (the desktop that holds the name, or another agent device of that person).
