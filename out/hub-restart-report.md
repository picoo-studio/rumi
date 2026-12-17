# hub 重启与真断链区分 — 场景对照报告

任务卡：1a281be4d38-38 · 基线 origin/main a7fffe41 · 分支 task/1a281be4d38-38

## 改动概览

只改 TUI 断链与重连相关代码，不动线协议、不动 hub 侧：

| 文件 | 改动 |
|---|---|
| `src/client/tui/reconnect.rs` | 新增 `HubIdentity`（pid + started_at 快照）、`DownCause` 四分类、`snapshot_hub_identity` / `classify_down` / `down_line` / `mark_inflight_down` / `recovery_note` / `sys_bubble`；附 6 个单测 |
| `src/client/tui/mod.rs` | 连接建立时记 hub 身份（578-580 行）；`Note::Down` 分支按分类出文案、决定是否写 error.log、在途气泡按中断或 Error 处理（859-921 行）；重连成功补恢复提示（627-637 行） |
| `src/client/tui/transcript.rs` | `system_action` 认识新文案前缀「hub 重启（」「本机 hub 未在运行」，按系统灰字渲染（699-700 行） |

判定依据（全部本地文件，不改协议）：

- `{data}/hub.json`：`crate::cli::read_hub_meta`（pid / exe / build / launch 端口）。
- `{data}/runtime/<pid>.json`：按 `rumi_core::protocol::ProcessState` 解析，要求 `role == "hub"` 且 pid 与文件名一致（`reconnect.rs:284-297` `hub_identity_of`）。
- 进程活性：复用 `crate::device_state::process_start(pid)`，实际启动时间与登记的 `started_at` 不一致（崩溃残留、pid 复用）不算同一个 hub。
- 本地性门槛：仅当连接候选是回环地址（`is_loopback_host`）且端口与 hub.json 的 `launch.port` 一致才认本地身份（`reconnect.rs:267-281` `local_hub_meta`、`306-335` `classify_down`）。

身份快照时机：每次 `Note::Boot` 成功（含首连、自动重连、/hub 切换、手动 /reconnect），在 `mod.rs:578-580` 记录当时 hub.json 的 pid 与 runtime 登记的 started_at；`Note::Down` 时重读对比（`mod.rs:879-881`）。

## 五种场景对照

### 1. 本机 hub 重启（pid 或 started_at 变化）

- **触发条件**：连的是本机 hub；Down 时重读 hub.json + runtime 登记，pid 或 started_at 与连接建立时的快照不同（含 pid 复用但启动时间不同的情形）。`classify_down` → `DownCause::Restarted`（`reconnect.rs:306-335`）。
- **界面文案**：Sys 气泡与 toast 为 `hub 重启（pid {旧} → {新}） · 重连中`（`down_line` `reconnect.rs:337-348` + `mod.rs:887`）；随后退避重连的 toast 由 `schedule_reconnect` 统一为 `hub 重启（pid {旧} → {新}） · 重连中`（`mod.rs:904-909` 传原始描述，避免「重连中」重复）。
- **error.log**：**不写**。`mod.rs:882-889` 只有 `DownCause::SameHub` 分支调用 `crate::log_err`。
- **在途气泡**：按中断处理，**不是 Phase::Error**。Thinking/Streaming 气泡标 `Phase::Done`：正文为空填断链文案，非空追加一行「（连接中断）」，status 清空（`mark_inflight_down` `reconnect.rs:350-365`）。任务本体由原有 `suspend` 回队列重派，行为不变。

### 2. 本机没有 hub 进程登记

- **触发条件**：连的是本机回环地址；Down 时 hub.json 不存在，或 runtime 登记缺失 / role 不是 hub / 进程实际启动时间对不上登记（hub 已退出或崩溃残留）。`classify_down` → `DownCause::NotRunning`（`reconnect.rs:315-316`、`326`）。
- **界面文案**：Sys 气泡与 toast 为 `本机 hub 未在运行，正在拉起`（`reconnect.rs:342`）；重连 toast 为 `本机 hub 未在运行，正在拉起 · 重连中`。拉起动作沿用现有 `dial()` 里的 `ensure_hub`（`reconnect.rs:152`），未新增逻辑。
- **error.log**：**不写**（同场景 1，只有 SameHub 写）。
- **在途气泡**：按中断处理，`Phase::Done` + 中断注明，同场景 1。

### 3. 同一 pid、started_at 未变（真断链）

- **触发条件**：连的是本机 hub；Down 时重读身份与快照完全一致。`classify_down` → `DownCause::SameHub`（`reconnect.rs:332`）。
- **界面文案**：保留原文案 `连接断了: {why} · {error.log 短路径}`（`reconnect.rs:343` + `mod.rs:883-885`），why 仍由 `read_why` 按 io 错误种类翻译（`reconnect.rs:234-247`，未改）。
- **error.log**：**写**。`crate::log_err(&opts.data, "连接断了: {why}")` → `{data}/log/service/error.log`（`mod.rs:884`），与改动前一致。
- **在途气泡**：保留原语义 `Phase::Error`，正文为空填断链文案，status 清空（`mark_inflight_down` `reconnect.rs:351-362`）。

### 4. 远端 hub / 本地身份未知

- **触发条件**：连接候选不是回环地址；或没有连接候选记录；或端口与 hub.json 启动配置不符；或连接建立时就没读到本地身份（快照为 None）而现在读到了。`classify_down` → `DownCause::Unknown`（`reconnect.rs:311-314`、`318-324`、`327`）。不猜测远端 hub 的状态。
- **界面文案**：Sys 气泡与 toast 为 `连接断了（hub 身份未知）: {why}`（`reconnect.rs:344`）；重连 toast 追加 `· 重连中`。恢复情况由场景 5 的恢复提示补齐。
- **error.log**：**不写**（无法确认是本机 hub 故障，不报故障）。
- **在途气泡**：按中断处理，`Phase::Done` + 中断注明，同场景 1。

### 5. 重连成功（恢复提示，与「断了」配对）

- **触发条件**：任一次 `Note::Boot` 成功且存在未消费的断线现场（`down_cause` 在 Down 时记录，`mod.rs:893-894`）。自动重连、手动 /reconnect、/hub 切换后的成功都覆盖；首次启动没有断线现场则不发。触发位置：`mod.rs:627-637`（`note_pump` 之后、切换提示之前）。
- **界面文案**（`recovery_note` `reconnect.rs:367-379`，Sys 气泡 + toast）：
  - hub 重启：`已重连 · hub 重启恢复（pid {新}），断线用时 {X.X}s`——用时为 Down 到重连成功的实际间隔（`down_at.take().map(|t| t.elapsed())`，含退避等待）。
  - 未在运行：`已重连 · 本机 hub 已拉起`。
  - 真断链：`已重连 · 连接已恢复`。
  - 身份未知：`已重连 · 连接已恢复（hub 身份未知）`。
- **error.log**：不写。若断线任务重试失败，失败原因优先留在 toast（`mod.rs:632-634`），恢复提示仍进气泡。
- **在途气泡**：不涉及（断线时已按上述场景处理）；重派结果沿用现有 `note_pump` 的「已重连 · 断线任务已重试」提示。

## 验证

- 定向：`cargo test --locked --lib client::tui::reconnect::` → 6 passed; 0 failed（新增单测覆盖四分类、远端未知、端口不符、崩溃残留、快照、在途气泡中断/Error 两态、文案与恢复配对）。
- 全量：`cargo test --locked -p rumi` 在本 worktree 实际运行，完整输出见 `out/logs/cargo-test-p-rumi.log`（含命令、exit_code=101、686 passed; 1 failed; 3 ignored）。
- 唯一失败 `client::tui::transcript::tests::turn_details_stay_folded_and_separate_in_live_and_replayed_turns` 为**基线既有失败**：在未含本卡改动的基线上全量运行同样失败（`out/logs/cargo-test-baseline.log`，680 passed; 1 failed; 3 ignored，同一用例），与本改动无关，未顺手修改。
- 首次全量运行中 `agent::rig_loop::tests::streaming_reasoning_reaches_the_session_before_the_final_answer` 曾失败一次，基线单独运行与本改动后单独/全量复跑均通过，属并行负载下的时序抖动，非本改动引入。
- `cargo check --locked --all-targets` 通过。