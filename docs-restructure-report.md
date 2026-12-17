# docs 过程文档移入 P- 笔记 — 交付报告（卡 1a281a543a3-2a2）

基线：`task/1a2819c0c39-b1@4eb8c4a0`（上一张卡已完成 docs 收敛、AGENTS.md 三节、断链清零，过程文档当时移入仓库内 `archive/docs-process/`）。本卡开工时 `origin/main` 已含该提交（`git merge-base HEAD origin/main` = `4eb8c4a061d31589afbbbaadd5fb56cd09f9e30e`），无需重做。本卡按 2026-12-17 用户口径把过程文档改为 `~/.rumi/notes/` 下的 P- 笔记，删除仓库内副本，并把 docs 准入规则写死在 AGENTS.md。

上一张卡的报告（同名文件旧版）由本报告替换，旧版可在提交 `4eb8c4a0` 回读。

## 步骤 1：三份过程文档写成 P- 笔记（rumi_note write）

删除前基线（`shasum -a 256 archive/docs-process/*.md` 实际输出）：

```
c684551404fa5321a1362dd73e404aa65ba5fdf7ff2909bea332e77ee98ce4fc  archive/docs-process/arch-improvement.md
1a9bcf81620c544933fca3c078f904e51e17b01bf7087c156aa41c4e05b44b68  archive/docs-process/cron-capability-archive-review.md
ddaaa5215efbe618505a4b6bc82db09ae15c4b4bba9345b11c9dfec57d3a5650  archive/docs-process/LEDGER-IDENTITY-20261217.md
956ed372343e94c995e1903e742970147c8c7493f174b15263e523c1fc1a1b73  archive/docs-process/README.md
```

rumi_note write 实际回执（笔记名／字节数／路径）：

| 原文档 | P- 笔记名 | write 回执 bytes | 回执 path |
|---|---|---|---|
| arch-improvement.md（7226 B） | `P-Rumi-架构改进评审.md` | 7725 | `~/.rumi/notes/P-Rumi-架构改进评审.md` |
| LEDGER-IDENTITY-20261217.md（7451 B） | `P-Rumi-账本身份定案-20261217.md` | 7924 | `~/.rumi/notes/P-Rumi-账本身份定案-20261217.md` |
| cron-capability-archive-review.md（8242 B） | `P-Rumi-cron存档对照裁定.md` | 8769 | `~/.rumi/notes/P-Rumi-cron存档对照裁定.md` |

三次 write 回执均带告警：`P- 项目笔记已 <N> 字节，超过 5KB（5120 字节）…`。按本卡要求整篇保留原文主体（各 7–8KB，低于 32KB 硬限），未拆篇；告警如实留痕。

每篇结构：三行头「管什么／现在到哪／下一步」＋空行＋原文主体。正文保真校验（python 读回笔记、去掉前 4 行头后与 git 基线 `4eb8c4a0` 中的原文逐字节比对）实际输出：

```
P-Rumi-架构改进评审.md body_bytes= 7225 orig_bytes= 7226 DIFF
P-Rumi-账本身份定案-20261217.md body_bytes= 7450 orig_bytes= 7451 DIFF
P-Rumi-cron存档对照裁定.md body_bytes= 8242 orig_bytes= 8242 MATCH
```

两处 DIFF 各差 1 字节，复核确认**仅为文件末尾换行**（rumi_note 写入时裁掉尾部换行；用 edit 补回尝试无效，回执 sha256 不变）。复核实际输出：

```
P-Rumi-架构改进评审.md orig endswith newline: True body==orig.rstrip('\n'): True body endswith newline: False
P-Rumi-账本身份定案-20261217.md orig endswith newline: True body==orig.rstrip('\n'): True body endswith newline: False
```

即：除末尾换行外正文逐字节一致；cron 一篇（原文件本无末尾换行）完全逐字节一致（body sha256 `1a9bcf81…` 与原文相同）。笔记全文 sha256（本地 shasum 复核）：

```
P-Rumi-架构改进评审.md      32b459870a3df05fbad19c93aa23fecca8302c37b1ee4958a976cb31e0b12633
P-Rumi-账本身份定案-20261217.md 1d9b9a3293d41cca7ec4fabab384e664882f3a78e66fa171d1287bf8cc1fa3c2
P-Rumi-cron存档对照裁定.md   77e0dab3d018ac496cde83d500b3e38db4f7fcf32623522c22bee7a2a784d622
```

`wc -c` 盘上实测：7725 / 7924 / 8769，与 write 回执一致。原文另可随时从提交 `4eb8c4a0` 的 `archive/docs-process/` 逐字节回读。

## 步骤 2：删除仓库内过程文档

- `docs/` 下三份文件在基线提交中已被上一张卡移出，本卡核实无需再删：`git ls-files docs | grep -E "arch-improvement|LEDGER-IDENTITY|cron-capability"` 无输出（exit 1）。
- `git rm -r archive/docs-process` 删除整个目录（3 份正文＋README.md，内容已入 P- 笔记；README 是上一张卡的抬头说明，随目录一并删除）。

`git ls-files docs` 实际输出：

```
docs/ARCHITECTURE.md
docs/GETTING-STARTED.md
docs/MAINTENANCE.md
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
```

`git ls-files archive` 实际输出：**空**（exit 0，无任何条目；工作区 `archive/` 目录已不存在）。

## 步骤 3：全仓引用修正

改动两处（其余命中见下方 rg 输出的逐条处理表）：

1. `docs/MAINTENANCE.md:64`：`逐条对照见 \`archive/docs-process/LEDGER-IDENTITY-20261217.md\`（历史定案记录，已移出 docs/）` → `逐条对照见 P- 笔记 \`P-Rumi-账本身份定案-20261217\`（\`~/.rumi/notes/\`，历史定案记录，不进仓库）`。
2. `AGENTS.md:54`（贡献指引 docs 准入规则）：由「移入 `archive/docs-process/`」改写为「一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记，不进仓库」（全文见步骤 4）。

`rg -n "arch-improvement|LEDGER-IDENTITY|cron-capability-archive-review|docs-process" -g '!target'` 全仓实际输出（在本报告落盘后、粘贴本段输出前执行）：

```
docs-restructure-report.md:3:基线：`task/1a2819c0c39-b1@4eb8c4a0`（上一张卡已完成 docs 收敛、AGENTS.md 三节、断链清零，过程文档当时移入仓库内 `archive/docs-process/`）。本卡开工时 `origin/main` 已含该提交（`git merge-base HEAD origin/main` = `4eb8c4a061d31589afbbbaadd5fb56cd09f9e30e`），无需重做。本卡按 2026-12-17 用户口径把过程文档改为 `~/.rumi/notes/` 下的 P- 笔记，删除仓库内副本，并把 docs 准入规则写死在 AGENTS.md。
docs-restructure-report.md:9:删除前基线（`shasum -a 256 archive/docs-process/*.md` 实际输出）：
docs-restructure-report.md:12:c684551404fa5321a1362dd73e404aa65ba5fdf7ff2909bea332e77ee98ce4fc  archive/docs-process/arch-improvement.md
docs-restructure-report.md:13:1a9bcf81620c544933fca3c078f904e51e17b01bf7087c156aa41c4e05b44b68  archive/docs-process/cron-capability-archive-review.md
docs-restructure-report.md:14:ddaaa5215efbe618505a4b6bc82db09ae15c4b4bba9345b11c9dfec57d3a5650  archive/docs-process/LEDGER-IDENTITY-20261217.md
docs-restructure-report.md:15:956ed372343e94c995e1903e742970147c8c7493f174b15263e523c1fc1a1b73  archive/docs-process/README.md
docs-restructure-report.md:22:| arch-improvement.md（7226 B） | `P-Rumi-架构改进评审.md` | 7725 | `~/.rumi/notes/P-Rumi-架构改进评审.md` |
docs-restructure-report.md:23:| LEDGER-IDENTITY-20261217.md（7451 B） | `P-Rumi-账本身份定案-20261217.md` | 7924 | `~/.rumi/notes/P-Rumi-账本身份定案-20261217.md` |
docs-restructure-report.md:24:| cron-capability-archive-review.md（8242 B） | `P-Rumi-cron存档对照裁定.md` | 8769 | `~/.rumi/notes/P-Rumi-cron存档对照裁定.md` |
docs-restructure-report.md:51:`wc -c` 盘上实测：7725 / 7924 / 8769，与 write 回执一致。原文另可随时从提交 `4eb8c4a0` 的 `archive/docs-process/` 逐字节回读。
docs-restructure-report.md:55:- `docs/` 下三份文件在基线提交中已被上一张卡移出，本卡核实无需再删：`git ls-files docs | grep -E "arch-improvement|LEDGER-IDENTITY|cron-capability"` 无输出（exit 1）。
docs-restructure-report.md:56:- `git rm -r archive/docs-process` 删除整个目录（3 份正文＋README.md，内容已入 P- 笔记；README 是上一张卡的抬头说明，随目录一并删除）。
docs-restructure-report.md:82:1. `docs/MAINTENANCE.md:64`：`逐条对照见 \`archive/docs-process/LEDGER-IDENTITY-20261217.md\`（历史定案记录，已移出 docs/）` → `逐条对照见 P- 笔记 \`P-Rumi-账本身份定案-20261217\`（\`~/.rumi/notes/\`，历史定案记录，不进仓库）`。
docs-restructure-report.md:83:2. `AGENTS.md:54`（贡献指引 docs 准入规则）：由「移入 `archive/docs-process/`」改写为「一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记，不进仓库」（全文见步骤 4）。
docs-restructure-report.md:85:`rg -n "arch-improvement|LEDGER-IDENTITY|cron-capability-archive-review|docs-process" -g '!target'` 全仓实际输出（在本报告落盘后、粘贴本段输出前执行）：
docs-restructure-report.md:95:| `AGENTS.md:54` | 已改写为 P- 笔记口径；命中词 `docs-process` 出现在新规则「也不在仓库内留 `archive/docs-process/` 之类的副本」一句中，是禁止性表述本身，非断链 |
docs-restructure-report.md:96:| `docs/MAINTENANCE.md:64` | 已改指 P- 笔记 `P-Rumi-账本身份定案-20261217`；命中词 `LEDGER-IDENTITY` 已不在该行（见上方 rg 输出，该行不再命中） |
docs-restructure-report.md:114:> **docs/ 准入规则。** `docs/` 只放三类文档：事实（`ARCHITECTURE.md` + `architecture/01..10`、`MAINTENANCE.md`）、引导（`GETTING-STARTED.md`）、贡献（本节）。过程文档（改进计划、裁定记录、身份语义定案、存档对照、复盘、迁移记录）一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记（`P-Rumi-` 前缀，正文三行头：管什么／现在到哪／下一步，保留原文主体），不进仓库，也不在仓库内留 `archive/docs-process/` 之类的副本。其他文档复述架构分层、模块职责、依赖方向时，改成指向 `ARCHITECTURE.md` 对应分册的相对链接；需要指过程文档的地方改指对应 P- 笔记名；配置项、路径、命令、兼容边界等事实内容保留。
AGENTS.md:54:**docs/ 准入规则。** `docs/` 只放三类文档：事实（`ARCHITECTURE.md` + `architecture/01..10`、`MAINTENANCE.md`）、引导（`GETTING-STARTED.md`）、贡献（本节）。过程文档（改进计划、裁定记录、身份语义定案、存档对照、复盘、迁移记录）一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记（`P-Rumi-` 前缀，正文三行头：管什么／现在到哪／下一步，保留原文主体），不进仓库，也不在仓库内留 `archive/docs-process/` 之类的副本。其他文档复述架构分层、模块职责、依赖方向时，改成指向 `ARCHITECTURE.md` 对应分册的相对链接；需要指过程文档的地方改指对应 P- 笔记名；配置项、路径、命令、兼容边界等事实内容保留。
```

逐条处理结果（快照中 `docs-restructure-report.md` 的行号是粘贴本段输出前的版本；粘贴后该文件自身行号顺延，命中数增加，均为本段证据引述）：

| 命中位置 | 处理结果 |
|---|---|
| `AGENTS.md:54` | 已改写为 P- 笔记口径；命中词 `docs-process` 出现在新规则「也不在仓库内留 `archive/docs-process/` 之类的副本」一句中，是禁止性表述本身，非断链 |
| `docs/MAINTENANCE.md:64` | 已改指 P- 笔记 `P-Rumi-账本身份定案-20261217`；命中词 `LEDGER-IDENTITY` 已不在该行（见上方 rg 输出，该行不再命中） |
| `docs-restructure-report.md` 各行 | 本报告自身：基线哈希、对照表与 rg 命令原文中的历史路径引用，均为证据引述，非活链接 |
| 其余（src/、crates/、docs/architecture/、GETTING-STARTED 等） | rg 无命中，无需处理 |

无未说明的断链。

## 步骤 4：AGENTS.md 三节与 docs 准入规则

`grep -n '^## ' AGENTS.md` 实际输出（三节标题行号）：

```
5:## 架构索引
44:## rumi 用法
48:## 贡献指引
```

贡献指引内准入规则全文（AGENTS.md:54）：

> **docs/ 准入规则。** `docs/` 只放三类文档：事实（`ARCHITECTURE.md` + `architecture/01..10`、`MAINTENANCE.md`）、引导（`GETTING-STARTED.md`）、贡献（本节）。过程文档（改进计划、裁定记录、身份语义定案、存档对照、复盘、迁移记录）一律用 rumi_note 写成 `~/.rumi/notes/` 下的 P- 笔记（`P-Rumi-` 前缀，正文三行头：管什么／现在到哪／下一步，保留原文主体），不进仓库，也不在仓库内留 `archive/docs-process/` 之类的副本。其他文档复述架构分层、模块职责、依赖方向时，改成指向 `ARCHITECTURE.md` 对应分册的相对链接；需要指过程文档的地方改指对应 P- 笔记名；配置项、路径、命令、兼容边界等事实内容保留。

架构索引、rumi 用法两节及「验证从小到大」「在任务 worktree 内合入」两段未动。

## 步骤 5：docs/ 事实文档完整性

`wc -l docs/ARCHITECTURE.md docs/architecture/*.md` 实际输出：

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

本卡对 docs/ 仅改 MAINTENANCE.md 第 64 行一处引用；ARCHITECTURE.md 与十个分册零改动（`git diff --stat` 见步骤 6）。

## 步骤 6：改动清单与合入

`git show --stat HEAD`（相对基线 `4eb8c4a0`，含本报告）实际输出：

```
 AGENTS.md                                          |   2 +-
 archive/docs-process/LEDGER-IDENTITY-20261217.md   |  86 ---------
 archive/docs-process/README.md                     |   3 -
 archive/docs-process/arch-improvement.md           | 102 ----------
 .../docs-process/cron-capability-archive-review.md |  46 -----
 docs-restructure-report.md                         | 215 +++++++++++----------
 docs/MAINTENANCE.md                                |   2 +-
 7 files changed, 120 insertions(+), 336 deletions(-)
```

纯文档改动，无代码/协议变更，按贡献指引无需跑测试（仓库无文档测试）。合入按贡献指引在本 worktree 内 `rumi worktree land`（rebase 到 origin/main 并推远端）；提交号与 land 实际输出见本卡回执（报告随提交入库，无法自含自身提交号）。