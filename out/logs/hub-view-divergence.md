# Hub 工具读侧与磁盘账本背离：根因报告（卡 1a284253db3-22d9）

日期：2026-12-17 21:30 前后（mac）。基线：worktree 已 rebase 到 `origin/main@02eef0c3`（含卡面输入版本 `ec137f7f`）。
结论：**未改代码，停手交回决策**。mac Hub 读侧无缺陷（实测正常）；smc 侧「找不到任务／cron 空」的根因是 **agent 工具读侧永远读本进程本地 data 目录、写侧却路由到所连远端 Hub** 的读写分离，叠加 smc TUI 经 prefer-hub 连 mac Hub 的跨机拓扑。把读侧改为跟随写侧路由属架构级改动且含产品取舍，超出本卡「patch 级、不改协议」边界，按卡面要求停手。④两失卡与①**不同根因**：系 16:21 人工 `rm -rf ~/.rumi/log/task`（先 tar 备份），快照完整保存在备份里，可恢复。

## 一、复现步骤与实测对照

### 1. smc 侧失败链（2026-12-17 21:06–21:16，cron run r1a28416f19f-1b4f 的 job 1a28416f1a0-1b50）

证据源：mac 盘 `~/.rumi/log/t/event/1a28416f1a0-1b50.jsonl`（job 工具事件转录，50 条）。该 job 由 smc agent 在 **SMC20502** 上执行（转录内 `ps -p 63512/78369`、`/Users/sm0397/.rumi/mcp.json` 均为 SMC 本机对象），事件回流 mac：

| 时间 | 动作 | 结果 |
|---|---|---|
| 21:06:32 | rumi_task board | 完成（141ms）→ 只见 SMC 本地旧卡（12-16 迁移批） |
| 21:06:32 | rumi_task show 1a282d32d5a-2f9 | 失败（79ms） |
| 21:07:33 | rumi_task show 1a283804d77-e7 / 1a283e405b2-d2 | 失败（151/79ms） |
| 21:08:02 | rumi_task show 1a283a1d9d7-4f9 | 失败（152ms） |
| 21:10:57 | rumi_cron show c-1a280b05e19-3ba4 | 失败（1ms） |
| 21:14:05 | rumi_task show 1a283e63b89-1d1；rumi_cron list | 失败（165ms）；完成（1ms，空） |
| 21:16:02 | rumi_task create → 1a284253db3-22d9（本卡） | **完成（60ms），卡落在 mac 账本** |

同一进程、同一时段：**写（create）落 mac，读（show/list/board/cron）全部落空**。

### 2. mac Hub 侧读侧正常（判别性对照）

mac Hub pid 28576（441d980，20:02 起，`--data ~/.rumi`，监听 `*:8787`，lsof 实测）未重启、未变化。copilot 执行器（本卡）由该 Hub 直接派生，读写同账本：

- 21:16 与 21:24 两次 `rumi_task show 1a283804d77-e7` → 完整卡面（status=doing，4 步骤，delivery_result 全文）。
- 21:24 `rumi_cron list` → 两条：`c-1a27edfc433-2f0`（*/5）、`c-1a280b05e19-3ba4`（0 */3，enabled，next_run=1797523200000）。
- 四张被报「找不到」的卡快照均在 mac 盘：`~/.rumi/log/task/{1a283804d77-e7,1a283a1d9d7-4f9,1a283e405b2-d2,1a283e63b89-1d1}.json`，deleted=False。
- 判别实验：mac 侧 `rumi_task show 1a282d32d5a-2f9` → **「找不到任务」**（快照确实已不在盘，见第四节）——与①四卡「在盘却对 smc 不可见」形成对照，证明①④根因不同。

### 3. 拓扑取证（SMC20502，经 reach ssh 只读实测，21:2x）

- smc TUI pid 63512（8b8617a，18:09 起）唯一 rumi 连接：`10.14.160.95:61382 -> 116.226.122.176:8787 (ESTABLISHED)`（`lsof -a -p 63512 -iTCP`）。
- SMC `~/.rumi/prefer-hub.json` = `{"host":"wt.picoo.studio","port":8787,...}`；`dscacheutil` 解析 wt.picoo.studio → **116.226.122.176**。即 TUI 经 prefer-hub 连到 mac Hub（8787）。
- SMC 本地账本：`~/.rumi/log/task/*.json` = **496 张**（12-16 迁移批旧卡）；`~/.rumi/log/cron/*.json` = **0**。SMC 本机另有旧 Hub pid 78369（476ba14，12-15 起）监听本机 8787，但 TUI 未连它。
- 由此：board 显示的「12-16 旧卡」= SMC 本地 496 张；cron list 空 = SMC 本地 0 条；show mac 卡失败 = SMC 盘上没有；create 落 mac = 写侧 RPC 到所连 Hub。全部症状一一对应。
- rumi_note 正常：笔记本就按本机 data 目录读写，smc 的笔记在 SMC 盘，读写同侧，不受影响。

## 二、根因（代码行号，基线 02eef0c3；441d9806..02eef0c3 未触及下列文件，运行中 Hub 行为一致）

**读侧永远本地盘：**
- `src/agent/tools/task.rs:317`（`call_task`）/`:342`（`call_async_task`）：`execute(&crate::data_dir_or_default(), …)` —— data 即本进程 data 目录。
- `src/agent/tools/task.rs:453-462`：List/Board/Show/Wait 在 `prepare` 内直接本地读（`list_tasks`:733、`board_tasks`:1105、`show_task`:824、`wait_task_with_poll`:1026）。
- 「找不到任务」文案：`task.rs:629`（`resolve_task` → `task_ops::resolve_task_id(data,id)`）、`:831`（show 投影失败）、`:1039`（wait）。
- show 投影 `projected(data,…)`（:830）、wait 的文件订阅 `TaskChanges::subscribe(data,…)`（:1036）都绑定本地盘。
- **写前校验也本地**：Reassign/Update/Control 在 `prepare` 里先 `resolve_task(data,…)`（:494/:511/:531）——远端卡连写操作都会在本地 resolve 这一步失败，只有 Create（无本地 resolve）能到达远端。这解释了 smc「只 create 成功」。
- `src/agent/tools/cron.rs:139-144`：list/show 直接读本地 `log/cron`；头注 :6-7 明文「读侧（list/show）直接读本地 log/cron」。`src/integrations/cron/edit.rs:59/:275`「找不到定时任务」。cron update 更是本地读改写（`cron.rs:194` `edit::update_def(&log,…)` 先读本地定义再 CronSave），远端定义同样改不到。

**写侧路由到所连 Hub：**
- `src/client/tui/mod.rs:106-107`、`src/client/runner.rs:138-139`：启动时 `task::configure(&opts.host, opts.port, &opts.token)` 把所连 Hub 写入 `CONNECTION`（task.rs:345-354）。
- `src/agent/tools/task.rs:1175-1225`：`resolve_mutating_route` → `resolve_task_route`：有 CONNECTION → **InProcess（RPC 到所连 Hub）**；否则 HUB_DISPATCH → HubLocal；否则 PreferredHub → `rpc_target(data)`（`src/client/device/hub_config.rs:40`，读 prefer-hub 配置）。
- cron 写侧：`cron.rs:186-218`，无 HUB_DISPATCH 时 `rpc_target(data)` TCP 回落。

**结论**：smc TUI 的 CONNECTION/prefer-hub 指向 mac Hub（wt.picoo.studio:8787），写侧 RPC 到 mac；读侧却读 SMC 本地 `~/.rumi`（496 旧卡、0 cron）。读写命中两本不同的账本，违反「只写一本账」的一致性预期。**mac Hub 的投影/可见性/加载均无缺陷**——失败的读请求从未到达 mac Hub。卡面假设的「mac Hub 读侧投影/过滤/加载跳过」不成立。

## 三、为什么停手不修（范围与取舍，交回提出人决策）

让读侧跟随写侧路由，需把 task 的 list/board/show/wait、写前 resolve/from 解析、cron 的 list/show/update 全部改为经 RPC 取远端账本。协议已有读消息可复用（`crates/rumi-core/src/protocol.rs:405-410` Tasks/TasksPacked/TaskDetail；:655 Crons 订阅），**不必改协议**，但：

1. **架构级**：读路径从「本地盘 + 文件订阅」整体换成「RPC + 轮询」，涉及两个工具的全部读动作与写前校验，wait 的 250ms 文件变更订阅（task.rs:1036）要改成远端轮询，输出形状（投影、分页、headline）需逐一对齐。远超「定位缺陷、最小改动」的 patch 尺度，属卡面禁止的 major 改造。
2. **产品取舍**：本地读是现行明文设计（cron.rs:6-7），换来离线可读、零网络延迟、Hub 宕机时仍可查盘。改远端优先后：Hub 不可达时读侧是 fail-closed 报错还是回落本地（回落即重新引入背离）？同机同 data 的 runner/TUI 是否保留本地快读（需要判定「所连 Hub 是否服务本地账本」，现无此握手）？这些是可用性与一致性的取舍，须提出人拍板。
3. **运维替代方案（不改代码即可消除本次事故）**：smc 侧工具读的是 SMC 本地账本，若 smc agent 的职责对象是 mac 账本，可让 smc 的查卡/cron 操作经 reach ssh 到 mac 执行（本次取证即如此），或把 smc TUI 的 data 目录与连接目标对齐到同一台机器。拓扑/部署调整不属代码缺陷修复，亦交回决策。

**阻塞点**：无技术阻塞；阻塞在「改动尺度硬约束 + 产品取舍」两条卡面红线上。

## 四、④ 两失卡（1a282d32d5a-2f9 / 1a282127afb-de8）删除路径——已查清，与①不同根因

时间线（mac，证据均可回读）：
1. 16:16 外部脚本 `~/.rumi/log/task-cleanup-20261217.py --apply`：按 created_ms 阈值删 846 留 117，清单 `task-cleanup-20261217.txt`；**两卡均在 KEEP**；16:18 `-verify.txt` 确认 117 张全在盘。
2. 16:20:46–16:20:56 人工终端操作（`~/.zsh_history` 行 2852-2855）：`ARCHIVE=~/.rumi/archive/task-20261217-162046`，`tar -czf $ARCHIVE/task-log.tar.gz -C ~/.rumi/log task` 并拷入清理清单。
3. **16:21:05 `rm -rf "$HOME/.rumi/log/task"`**（history 行 2856，时间戳 1797495665）——117 张 KEEP 卡（含 2f9/de8）整目录删除；16:21:13 重启 rumi。**16:26:00 再次 `rm -rf`**（行 2858，1797495960），随后 killall + 重启。
4. 现盘 9 张卡全部为 18:15 之后新建，与整目录删除一致。
5. 排除 Hub 代码：prune 只按保留集回收 `log/jobs` 行与孤儿工件，**快照（含软删）永不物理删除**（`src/hub/prune.rs:350-356` 注释与 `retention_ids` 语义；`cleanup_task_artifacts`:409 只动工件事件）；当日 19:17:17 清理日志 `task=0`（`log/service/error.log`）。账本软删只标 deleted=True 不删文件。删除者是人工 rm，不是任何代码路径。

**备份完好，可恢复**（未执行恢复——恢复 doing/paused 卡会重新进入调度，且 2f9 已由 22ee 替代，属运维决策）：
- 备份：`~/.rumi/archive/task-20261217-162046/task-log.tar.gz`，sha256 `d8f11a6b100eb402502044521ce9ce43bacaa5639031d105084496001771d0d8`，含 **117 张卡 JSON**（与 KEEP 数吻合）及 log/lock/event/job 工件。
- 实测读取：`task/1a282d32d5a-2f9.json` → paused、deleted=False；`task/1a282127afb-de8.json` → done、deleted=False。
- 恢复参考（先解到临时目录核对，再选择性拷回，避免整目录覆盖现有 9 张新卡）：
  ```
  mkdir -p /tmp/rumi-task-restore && tar -xzf ~/.rumi/archive/task-20261217-162046/task-log.tar.gz -C /tmp/rumi-task-restore
  # 核对后按需：cp /tmp/rumi-task-restore/task/<id>.json ~/.rumi/log/task/
  ```
- 「两机皆失」：两卡本就只存在于 mac 账本（SMC 盘从未有过），SMC 侧查无属正常；mac 侧失而复得的路径即上述备份。

## 五、本轮验证（可在同一提交复跑）

- `git rebase origin/main` → HEAD=02eef0c3，工作区除本报告外无改动（`git status` 干净）。
- `cargo test --locked -p rumi` → **707 passed; 0 failed; 4 ignored**（lib）+ main 0；exit 0。
- 实测回执：第一节 mac 侧 show/cron list 成功、2f9 判别性失败；SMC 侧 lsof/DNS/账本计数。
- 未验证项：无代码修复，故无「修后恢复」实测——smc 侧读侧恢复取决于第三节的决策，本轮不冒报。

## 六、给提出人的决策点

1. 是否立项把 agent 工具读侧改为跟随写侧路由（架构级，含离线/延迟/同机快读取舍）？若是，建议单独开卡并先定 fail-closed 语义。
2. 短期是否以运维手段对齐 smc 的读写目标（查 mac 账本经 reach ssh，或调整 TUI data/连接拓扑）？
3. 是否从备份恢复 2f9/de8 及其余 115 张 KEEP 卡（恢复即重新可见/可调度，需逐卡定夺）？
4. 次要卫生问题（非本卡目标，未动）：mac `~/.rumi/mcp-configs.json` 含 `/Users/sm0397` 路径条目，在 mac 上不可用。