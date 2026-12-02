# Hub 断连兜底：不放弃重连 + 本机 hub 降级

## 目标

主 hub 不可达时，客户端不进入死状态：判据是「还能输入、还能看本地数据、还能跑本机工具」。
具体拆四层，可分层独立落地：

- L1 不放弃：断线后无限重连，只在不可恢复原因时停。
- L2 候选链：主 hub → 本机 hub，逐个试。
- L3 本机自启：候选到本机但本机没起 hub，就拉起来。
- L4 回主：主 hub 恢复后怎么回去（本设计默认不自动回）。

非目标：两个 hub 的任务数据合并、双向同步、断线期间对外发消息。

## 现状（查证结论）

1. **6 次就彻底放弃**：`RECONNECT_MAX = 6`（`src/client/tui/mod.rs:99`），`schedule_reconnect`（`src/client/tui/reconnect.rs:30`）超限只留 toast「不再重连」；退避 200ms×2^(n-1) 封顶 6.4s（`reconnect.rs:22`），累计约 12.6 秒后无任何恢复路径。
2. **单地址**：host/port 来自 `--host` 或 `prefer-hub.json`（`src/cli/mod.rs:660`，`src/client/device.rs:510`），`PreferredHub` 只有 host/port/token，没有备选列表。
3. **本机自启代码已存在，但被显式关掉**：`ensure_hub`（`src/cli/mod.rs:937`）只在 `is_loopback(host)` 且 `auto_spawn_hub_enabled` 为真时拉起；`auto_spawn_hub_enabled`（`src/cli/mod.rs:47`）在 `prefer-hub.json` 有 host 时返回 false，连远端时 `ensure_hub` 直接 `Err("hub 不在（已配置 hub，断线仅重连）")`。所以「客户端兜底拉本机 hub」缺的不是能力，是分支。
4. **runner 不放弃但也救不了**：`src/client/runner.rs:141` 无限重连、退避同样封顶 6.4s；无候选链、不拉本机 hub，每 6.4s 往 `error.log` 写一行。
5. **兜底要换 token**：本机 hub 口令在 `data/hub.token`，`auto_local_loopback_token`（`src/cli/mod.rs:710`）已能读，但只在 host 是 loopback 时生效。兜底链切换到本机时必须换用它，否则会拿主 hub 口令去打本机 hub，被鉴权拒。
6. **兜底看到的是本机的板子**：任务与队列都持久化在本机 data（`dispatch_log::task`、`log/queue.json`，`src/hub/scheduler.rs:34`）。本机 hub 起来后读本机文件，与主 hub 的板子是两套，不合并。

## L1 不放弃重连

- `RECONNECT_MAX` 语义从「终止」改为「快速失败计数」：不再用于停止，仅用于决定是否提示「仍未连上」。终止只留给不可恢复原因：口令被拒、被同人改名踢出、用户显式退出。
- 退避改为 `min(200ms×2^(n-1), 30s)` 并加 ±20% 抖动，无限次。封顶从 6.4s 提到 30s，避免长断线期每 6.4s 打一次握手和一行日志。
- 所需改动：`Note::Boot` / `Note::Down` 的错误从 `String` 改为带 kind 的枚举（`Transient` / `Auth` / `Kicked`），否则无法区分「断线」与「口令错」。这是 L1 唯一的内部接口变更，影响 `dial`、`ensure_hub` 的错误出口与既有断言。
- UI：toast 常驻「重连中 第 n 次 · 下次 12s」，连上即清；不再出现「不再重连」。

## L2 候选链

- `prefer-hub.json` 兼容扩展，老文件原样可用：

```json
{"host": "hub.example", "port": 8787, "token": "...",
 "fallback": [{"host": "127.0.0.1", "port": 8787}]}
```

- 候选链 = `fallback`（缺省时等价于 `[{127.0.0.1, 8787}]`）。主 hub 始终在链首。
- 单轮策略：按链序尝试，**只对「连不上 / 握手超时」推进到下一个候选**；鉴权失败立即终止本轮并报错，不静默滑到本机（防止口令配错被掩盖成“降级成功”）。
- 每轮重试都从链首开始，主 hub 恢复即自然回到主 hub（无需额外探测逻辑）。
- 切候选时同步切 token：loopback 候选走 `hub.token`（复用 `read_trimmed_token_file`）。
- 落点：`src/client/device.rs` 加 `hub_candidates(data) -> Vec<Candidate>`；`reconnect.rs` 的 `schedule_reconnect`/`dial` 改为吃候选下标；`runner.rs` 复用同一函数。

## L3 本机自启

- 新函数 `ensure_local_hub(data, port)`，内部复用 `start_and_wait` + `auto_spawned_hub_launch(port)`（`src/cli/mod.rs:956`），守卫照旧：`in_task_process()` 拒绝（任务执行者只能连已有 hub）、`protected_data_dir` 拒绝、端口已被本机 hub 占用则直连。
- 触发条件从「`prefer-hub.json` 没 host」放宽为「当前候选是 loopback 且 `fallback_auto_start` 未关」，默认开。也就是说主 hub 配了也允许拉起本机 hub。
- 端口不漂：固定 8787。占用了但连不上按陈旧处理（`note_stale_hub` 已有），不自动换端口，避免配置文件多处不一致。

## L4 回主 hub

- 默认 **sticky**：兜底连上后不主动切走，UI 常驻一行「兜底：本机 hub（主 hub 不可达）」，`/reconnect` 即从链首重跑。
- 可选 `auto_switch_back`（默认 false）：仅当无 inflight、队列空、无流式气泡时，后台每 30s 探一次主 hub，通了静默换（换连接的重放机制已有：`Note::Boot` → `retain_replayable` / `mark_reissue`）。风险是切换瞬间丢流式输出，所以默认不开。

## 数据边界（必须显式告知用户）

- 兜底期间看到的是**本机的板子**，不是主 hub 的板子；同 id 任务在两处可能分叉，本设计不做合并。
- 兜底 hub 起来会跑本机 cron 与本机派发。若主 hub 恢复后两处都跑，存在重复触发。当前 `rumi serve` 无 `--no-cron` 开关，做到「兜底期 cron 暂停」需要动 hub 调度入口。

## 落地顺序与代价

| 阶段 | 改动面 | 效果 | 代价 |
|---|---|---|---|
| L1 | 错误类型改枚举 + `reconnect.rs` + `runner.rs` 退避 | 断线从「死」变「等」，最痛的一环先解 | 接口变更牵连既有断言，约 1 天 |
| L2 | `device.rs` 候选链 + `prefer-hub.json` 加字段 | 主 hub 死可连本机，需本机已有 hub | 半～1 天 |
| L3 | `ensure_local_hub` + 放宽自启条件 | 本机没 hub 也能兜底 | 半天；需实测 pid/hub.json 复用不打架 |
| L4 | sticky 提示（必做）+ auto_switch_back（可选） | 用户知道自己在哪套数据上 | sticky 半天 |

## 验收

1. 断主 hub 后 60 秒内客户端仍可输入，`error.log` 每 30s 一行以内，UI 显示「重连中 第 n 次」。
2. 主 hub 恢复后 ≤35s 自动连回主 hub，未完成任务重新申请，已提交消息不重复入账。
3. 主 hub 不可达且本机无 hub → 本机 hub 在 ≤10s 内起来并连上，UI 明确标注「兜底：本机 hub」。
4. 口令错（鉴权拒）时不降级、不无限重连，直接报错。
5. `in_task_process` 下不拉本机 hub（既有守卫不回归）。
6. runner 在同一链路下复用候选，断主 hub 时也能兜到本机。

## 回滚

L1/L2/L3 各自独立提交；`prefer-hub.json` 删除 `fallback`/`fallback_auto_start` 即回到单地址行为，`auto_switch_back` 默认 false，无需回滚代码。