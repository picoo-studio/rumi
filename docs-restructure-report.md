# docs/ 重组交付报告（卡 1a2819c0c39-b1）

基线：本 worktree HEAD `3f263236`（task/1a2819c0c39-b1）。纯文档改动，未动 `src/`、测试、Cargo 配置；按卡面约定未跑 cargo test。

## 1. 逐文件处置（原有 6 个顶层文档 + 10 个分册）

| 文件（改动前路径） | 处置 | 理由 |
|---|---|---|
| `docs/ARCHITECTURE.md` | 保留，逐字节不动 | 事实文档：架构主文档，本次重组的链接目标 |
| `docs/architecture/01-core-and-foundation.md` | 保留，逐字节不动 | 事实分册：rumi-core + src 顶层基础设施 |
| `docs/architecture/02-agent-runtime.md` | 保留，逐字节不动 | 事实分册：agent 运行时 |
| `docs/architecture/03-agent-tools-and-prompts.md` | 保留，逐字节不动 | 事实分册：agent/tools + prompts |
| `docs/architecture/04-hub-dispatch.md` | 保留，逐字节不动 | 事实分册：hub 派发与调度 |
| `docs/architecture/05-hub-jobs-and-services.md` | 保留，逐字节不动 | 事实分册：jobs 执行收口 + 服务面 |
| `docs/architecture/06-ledger.md` | 保留，逐字节不动 | 事实分册：ledger 账本 |
| `docs/architecture/07-cli-presentation-security.md` | 保留，逐字节不动 | 事实分册：cli + presentation + security |
| `docs/architecture/08-client-transport.md` | 保留，逐字节不动 | 事实分册：client 非 TUI |
| `docs/architecture/09-tui.md` | 保留，逐字节不动 | 事实分册：client/tui |
| `docs/architecture/10-integrations.md` | 保留，逐字节不动 | 事实分册：integrations |
| `docs/GETTING-STARTED.md` | 精简（782 → 770 行） | 引导文档保留。§4.1「一句话架构」的 ASCII 图与 §4.2「五个部件各管什么」职责表复述架构主文档 §1/§2 的整体形状与模块职责，改为指向 `ARCHITECTURE.md` §1/§2/§6 与 `architecture/06-ledger.md` 的相对链接；类型分层段（CronDef/CronItem、Job/ServerMsg::Job、TaskRecord/Task）同样改为链接，保留「改字段先弄清谁需要它」指引与任务列表快照/TaskDetail 的协议行为事实。另把首段对已不存在的 `docs/ONBOARDING.md`／`docs/CONFIG-GUIDE.md` 的死引用改为不含路径的历史说明（断链清零）。配置项、路径、命令、兼容边界（§一～§三、§4.3–§4.10、FAQ）全部未动 |
| `docs/MAINTENANCE.md` | 精简（162 → 162 行，2 处改写） | 事实文档保留。① `src/prompts/` 三层划界段：内核策略层的职责枚举复述分册 03，改为指向 `architecture/03-agent-tools-and-prompts.md` 的相对链接；协议冻结清单（兼容边界）与数据层可调清单（配置事实）保留。② 第 64 行对 `docs/LEDGER-IDENTITY-20261217.md` 的引用改写为新路径 `archive/docs-process/LEDGER-IDENTITY-20261217.md`。目录语义表、清理安全性、实测体积、历史裁剪损失（67.23% 悬空等事实记录）、卡片可见性/收口/归档定案、迁移与兼容口径全部未动 |
| `docs/arch-improvement.md` | 移出 → `archive/docs-process/arch-improvement.md` | 过程文档：架构改进计划与进度，不是事实来源 |
| `docs/LEDGER-IDENTITY-20261217.md` | 移出 → `archive/docs-process/LEDGER-IDENTITY-20261217.md` | 过程文档：身份语义定案的可回读证据记录 |
| `docs/cron-capability-archive-review.md` | 移出 → `archive/docs-process/cron-capability-archive-review.md` | 过程文档：存档对照一次性裁定 |

新增：`archive/docs-process/README.md`（3 行抬头说明：三个文件是历史过程记录、不作为事实来源，正文逐字节保留）。抬头说明放在目录 README 而非被移动文件内，以满足「移动前后正文逐字节一致」。贡献指引并入 `AGENTS.md`（未新增 docs/CONTRIBUTING.md），docs/ 收敛为事实（ARCHITECTURE.md + architecture/01..10、MAINTENANCE.md）＋引导（GETTING-STARTED.md）两类加 AGENTS.md 内的贡献节。

`README.md` 未改：rg 确认其中无对被移出文档的引用，现有链接（GETTING-STARTED 各锚点、AGENTS.md）均仍有效。

## 2. AGENTS.md 三节（27 → 54 行）

- **架构索引**：指向 `docs/ARCHITECTURE.md`，新增 10 个分册的覆盖范围表（全部相对链接）；原「要改什么→从哪里读」表 11 行原样保留；「只写一本账」「话术不是协议」「执行器外部注入」三段原文保留。
- **rumi 用法**：配置（§三）、运行（§二）、CLI（§4.10）、任务卡（§4.3）、cron（§4.6，`rumi_cron` 与 `rumi channel cron` 入口）指向 `docs/GETTING-STARTED.md`；持久数据与兼容边界指向 `docs/MAINTENANCE.md`；保留「验证用临时数据目录，不碰真实 ~/.rumi」。
- **贡献指引**：验证从小到大（原文保留）；在任务 worktree 内用 `rumi worktree land` 合入（rebase 到 origin/main 并推远端），不在主 checkout 做 merge／rebase／cherry-pick，不裸跑 rumi 交互界面；docs/ 准入规则（只放事实／引导／贡献，过程文档移 `archive/docs-process/`，复述架构改相对链接、事实保留）。

## 3. 断链核对（实际命令与输出）

命令：`rg -n "arch-improvement|LEDGER-IDENTITY|cron-capability-archive-review" -g '!target'`（改动后全仓实际输出）：

```
docs/MAINTENANCE.md:64:- **旧自由整数 `priority`**：合法档位是 P0=2 / P1=1 / P2=0，另有哨兵 `AUTO_PRIORITY=i32::MIN`。旧卡里超出 {0,1,2} 的自由整数（如 50、99）过去被 `tier_from_priority` 静默显示成 P0。现在 `migrate_legacy` 对**已不再排期**的卡（`deleted`、已收口/归档搬走、或执行已终态）把它们显式归一到 P1，原值存入 `legacy_priority` 备查，不再静默塌成 P0。**仍会排期的活跃卡（planned/queued/running/paused）不改写**：调度器按原始整数排序，那里的自由整数是有意义的排队权重，改写会动到真实调度顺序。实测受影响卡全是终态或已删除，无调度副作用；逐条对照见 `archive/docs-process/LEDGER-IDENTITY-20261217.md`（历史定案记录，已移出 docs/）。
archive/docs-process/README.md:3:本目录存放从 `docs/` 移出的过程／决策／裁定记录，正文逐字节保留原样：`arch-improvement.md`（架构改进计划与进度）、`LEDGER-IDENTITY-20261217.md`（账本身份语义定案记录）、`cron-capability-archive-review.md`（cron-capability 存档一次性裁定）。当前架构事实以 `docs/ARCHITECTURE.md` 与 `docs/architecture/` 分册为准，长期口径见 `docs/MAINTENANCE.md`。
```

逐处处理结果：

| 命中 | 处理 |
|---|---|
| `docs/MAINTENANCE.md:64` | 已改写为新路径 `archive/docs-process/LEDGER-IDENTITY-20261217.md`（改动前该行引用 `docs/LEDGER-IDENTITY-20261217.md`，是全仓唯一旧路径引用；代码注释、README、脚本均无命中） |
| `archive/docs-process/README.md:3` | 保留：新增的抬头说明本身，按文件名列举被归档文档，非断链 |

改动前基线 rg 同命令仅命中 `docs/MAINTENANCE.md:64` 一处（被移动文档自身除外）。另核对：`rg -n "一句话架构|五个部件各管什么" -g '!target'` 零命中（被精简标题无外部引用）；README 与 GETTING-STARTED 互链锚点（`#11-依赖`、`#二快速开始`、`#34-llm…`、`#410-cli-子命令`、`MAINTENANCE.md#任务运行方式`）对应标题均未改动。

## 4. 移动证据（逐字节一致）

移动方式：`git mv docs/<file> archive/docs-process/<file>`，未加改任何正文。

| 文件 | 移动前 | 移动后 |
|---|---|---|
| arch-improvement.md | `docs/arch-improvement.md` | `archive/docs-process/arch-improvement.md` |
| LEDGER-IDENTITY-20261217.md | `docs/LEDGER-IDENTITY-20261217.md` | `archive/docs-process/LEDGER-IDENTITY-20261217.md` |
| cron-capability-archive-review.md | `docs/cron-capability-archive-review.md` | `archive/docs-process/cron-capability-archive-review.md` |

`shasum -a 256` 移动前（docs/ 下）与移动后（archive/docs-process/ 下）逐一相同：

```
c684551404fa5321a1362dd73e404aa65ba5fdf7ff2909bea332e77ee98ce4fc  arch-improvement.md
ddaaa5215efbe618505a4b6bc82db09ae15c4b4bba9345b11c9dfec57d3a5650  LEDGER-IDENTITY-20261217.md
1a9bcf81620c544933fca3c078f904e51e17b01bf7087c156aa41c4e05b44b68  cron-capability-archive-review.md
```

`git diff --cached --stat -M`（相对基线 3f263236，三个移动均为 0 行变更）：

```
 AGENTS.md                                          | 29 +++++++++++++++++++++-
 .../docs-process}/LEDGER-IDENTITY-20261217.md      |  0
 archive/docs-process/README.md                     |  3 +++
 {docs => archive/docs-process}/arch-improvement.md |  0
 .../cron-capability-archive-review.md              |  0
 docs/GETTING-STARTED.md                            | 24 +++++-------------
 docs/MAINTENANCE.md                                |  4 +--
 7 files changed, 39 insertions(+), 21 deletions(-)
```

`git diff --cached -M --summary`：

```
 rename {docs => archive/docs-process}/LEDGER-IDENTITY-20261217.md (100%)
 create mode 100644 archive/docs-process/README.md
 rename {docs => archive/docs-process}/arch-improvement.md (100%)
 rename {docs => archive/docs-process}/cron-capability-archive-review.md (100%)
```

## 5. 架构文档完整性（wc -l 实际输出）

`wc -l docs/ARCHITECTURE.md docs/architecture/*.md`（改动后）：

```
     308 docs/ARCHITECTURE.md
     320 docs/architecture/01-core-and-foundation.md
     211 docs/architecture/02-agent-runtime.md
     223 docs/architecture/03-agent-tools-and-prompts.md
     211 docs/architecture/04-hub-dispatch.md
     235 docs/architecture/05-hub-jobs-and-services.md
     257 docs/architecture/06-ledger.md
     125 docs/architecture/07-cli-presentation-security.md
     134 docs/architecture/08-client-transport.md
     444 docs/architecture/09-tui.md
      74 docs/architecture/10-integrations.md
    2542 total
```

与改动前基线逐文件一致（308/320/211/223/211/235/257/125/134/444/74），且 `git diff --cached --stat` 中不含这 11 个文件——零删改。

## 6. 改动后目录树

`find docs archive -type f | sort`：

```
archive/docs-process/arch-improvement.md
archive/docs-process/cron-capability-archive-review.md
archive/docs-process/LEDGER-IDENTITY-20261217.md
archive/docs-process/README.md
docs/ARCHITECTURE.md
docs/architecture/01-core-and-foundation.md
docs/architecture/02-agent-runtime.md
docs/architecture/03-agent-tools-and-prompts.md
docs/architecture/04-hub-dispatch.md
docs/architecture/05-hub-jobs-and-services.md
docs/architecture/06-ledger.md
docs/architecture/07-cli-presentation-security.md
docs/architecture/08-client-transport.md
docs/architecture/09-tui.md
docs/architecture/10-integrations.md
docs/GETTING-STARTED.md
docs/MAINTENANCE.md
```

docs/ 顶层不再有 `arch-improvement.md`、`LEDGER-IDENTITY-20261217.md`、`cron-capability-archive-review.md`。

## 7. 行数对照与验证口径

| 文件 | 改动前 | 改动后 |
|---|---|---|
| AGENTS.md | 27 | 54 |
| docs/GETTING-STARTED.md | 782 | 770 |
| docs/MAINTENANCE.md | 162 | 162 |
| README.md | 83 | 83（未改） |
| docs/ARCHITECTURE.md + 10 分册 | 2542 | 2542（未改） |

纯文档改动，按卡面约定不跑 cargo test；验证为上述 rg／wc／find／shasum／git diff 实测。最终提交号与落地结果见任务回执（land 会 rebase，提交号以落地后为准）。