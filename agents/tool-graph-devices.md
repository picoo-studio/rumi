# 工具职责图·设备与跨机路由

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

