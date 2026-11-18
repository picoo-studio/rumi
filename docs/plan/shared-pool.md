# 共享任务池：接入权威 Hub 工作席

## 拓扑与席位

一台权威 Hub 保存任务池并统一调度；Mac 与服务端设备都可以是执行节点。
任一端连接同一权威 Hub 才看到同一任务池；设备同步不会合并两个 Hub 的任务数据。
本页不更改调度、runner 选择或 Tasks 设备筛选。

Mac 工作席应使用 `--edit` 挂权威 Hub，使 `rumi_devices list` 出现
`person/device/rumi` 执行终点。`--chat` 只看/聊天，不提供该设备的 rumi 工作席，
不能把在线聊天席当成可执行席。`--edit` 也是当前客户端默认值，建议显式写出。

同人多设备、不同人的 editor 可以并存，各自领取指定到本设备的任务，不互相挤占。
全局 rumi 挂载归属不因其他人接入而被抢走；它不限制各设备的执行资格。

current 中未显式指定执行者的会话优先使用发送设备的 runner；本机执行端不在线
或后台槽位已满时，按现有规则选择可用 runner，并在任务状态中记录回落原因。
显式 `@agent` 按挂载设备路由，不因本机优先而改派；身份能力与链接绑定仍保留
现有约束。普通会话、Tasks 创建与派发入口遵循同样的回落规则；全局资源锁冲突
由调度器保留任务排队，不在回落选路时丢弃任务。

## 一键进入

先按本地 SSH 配置建立到权威 Hub 的隧道，再在终端运行：

```sh
rumi --edit
```

无需为每次启动重复输入地址。可选本地文件为 `{data}/prefer-hub.json`；
`{data}` 按 `--data`、`RUMI_DATA`、默认 `~/.rumi` 的顺序确定。
手动创建文件即可，不修改或同步业务任务数据。配置含口令时限制为仅本人可读
（例如 `chmod 600`），不要提交到仓库或粘贴进日志。

以下名称均为虚构示例；实际地址由 DNS、Tailscale 或本地 SSH 配置动态解析：

```json
{"host":"pool.example.invalid","port":18787}
```

`host`、`port`、`token` 均可省略（或设为 `null`）；未配置时分别使用
`127.0.0.1`、`8787`、空口令。`host` 去除首尾空白后须为主机名或裸 IP，
不能带协议、端口或路径；IPv6 不加方括号。`port` 为 1–65535 整数；
`token` 为字符串，按原值使用。未知字段、类型错误、无效地址、读取错误会明确报错，
不会忽略后静默使用本机默认值；文件不存在则保持原默认行为。

客户端**仅在未传 `--host` 时读取**此文件；显式 `--port` / `--token` 分别覆盖偏好值。
显式 `--host` 会跳过整个文件（包括其中的口令与端口），其余未指定参数回到原默认值，
避免误把权威 Hub 口令发给另一地址。`rumi serve` 和 `--help` 不读取偏好。
本配置仅用于交互客户端，不改变 `task`、`cron`、`send` 等独立子命令的连接逻辑。

### 隧道

可通过本地 SSH 别名建立转发（`pool-hub` 为虚构别名；用户、目的地址由本地 SSH
配置提供，代码不写死人名、机器名、用户名或 IP）：

```sh
ssh -N -o ExitOnForwardFailure=yes -L 18787:localhost:8787 pool-hub
```

此时偏好文件改为 `{"host":"localhost","port":18787}`，按需自行加入口令。
若采用反向隧道，让权威 Hub 一侧连接另一侧提供的入口，需按实际网络方向配置 `-R`，
并保证转发最终落到同一权威 Hub；不要把本机独立 Hub 当成权威池。
先确认隧道畅通、端口未被其他服务占用，再进入工作席。
现有客户端对不可达 loopback 地址仍可能尝试启动本地 Hub；偏好配置不改变这一机制，
因此隧道断开时不要继续进入工作席，以免误建本地独立池。

## 设备与派活

Duty 只描述职责语义；Place（cwd/context）按领取任务的执行设备在本机解析（含 `~` 展开与存在性校验），两者分离。

`rumi device sync` 从当前 tailnet 同步 linked-devices（展示候选），不启动远端执行席，
也不证明在线或连通。随后在权威 Hub 的会话中调用 `rumi_devices list`，
复制实际返回的精确 target；用 `ping` 获取定向回执，再用 `assign` 指定设备/agent。
不要手拼或硬编码 `person/device/rumi`，更不能用用户广播替代设备定向派发。
`assign` 返回 job_id 仅表示入队，不表示执行完成。

检查已配置的 Hub 与精确设备目标时，可在本机运行
`rumi device connection-status --device 'person/device/agent' --data DIR`；
该命令读取该数据目录的 Hub 地址和口令，并要求定向 ping 回执。
工具 `rumi_devices` 的 `connection_status` 动作在当前 Hub 上做同样的检查。
这只是连接诊断，不建立隧道，也不切换或重启 Runner。

## 验收清单

- 虚构 prefer-hub 文件能被加载；无文件/空配置保持默认。
- `--host` 跳过偏好，`--port` / `--token` 单项覆盖；serve 不受偏好影响。
- 非法字段有可读错误，错误不回显口令。
- Mac 以 `--edit` 连权威 Hub 后，list 中存在其 `person/device/rumi`；
  chat 只看，不冒充执行席；异人 editor 不抢，同人多设备并存。
- 两端连接同一权威 Hub，查看同池；device sync 后使用 list 的精确 target
  完成 ping 回执与 assign 执行结果核对。此项是部署验收，不以单元测试替代。
- 代码及测试无真实身份或地址硬编码；改动仅本卡领地；中文提交，不重启、不 push。
