# 工具职责图·Android 真机（android-mcp）

### 口径：设备操作只经 android-mcp，先独占再动手

- 服务端是 `third_party/max-qa-agent/tools/android-mcp/android-mcp`（内嵌各架构二进制，脚本按 `uname` 自路由）。不退回 `adb` 直连，也不切旧 `app-execution-mcp`。
- 每次任务先 `list_devices({})` 看在线设备与 `occupied`，选定 `device_id` 后 `occupy_device` 拿 `device_token`，后续调用全程带上；收尾 `release_device`（本机白名单暂未放行这两个，见下条）。设备被别的会话占住就报告阻塞，不绕过锁。
- 待测 APK 与内置辅助应用 `dev.androidmcp` 严格分开：包名、版本、启动组件只从 `get_app_info(apk_path=绝对路径)` 或设备实装查询取，不从文件名、旧会话、辅助 APK 推断。
- 当前白名单只开只读 11 项；`install_app`、`start_app`、`act_node`、`swipe`、`click_coordinate`、`clear_app_data`、`uninstall_app` 都未开。需要时按「设备与跨机路由 › 注册」加白名单并重启 hub，不当场找替代通道。
- 白名单是服务端的子集，别把「没这个工具」当服务端没有：服务端 21 个工具，本地 `mcp.json` 的 `android-mcp.tools` 只列 11 个只读名，`occupy_device`/`release_device` 也不在其中（2026-12-03 本机二进制 `tools/list` 实测，schema 16,126B）。因此本机拿不到 `device_token`，除 `list_devices`、`get_app_info` 外都断在第一步；要真机交互先扩白名单并重连，不拿 `adb` 顶替。
- `clear_app_data`、`uninstall_app` 会清登录与业务数据；付款、下单、删除、提交这类产生业务结果的操作先要明确授权。

### UI 快照：node_id 属快照，错误码不是缺陷

- `observe_ui` 返回 `snapshot_id`、`raw_data_path` 和节点 `node_id`；`node_id` 只属于产生它的那次快照，换快照必须重新定位，数字相同也不能沿用。
- 三个错误分开读：`UNSTABLE_SNAPSHOT` 只说明这次采集没成（宿主自采 3 次、间隔 1/2 秒，不再叠 sleep）；`ACTION_OUTCOME_UNKNOWN` 表示结果未知，先 `observe_ui` 复查现状再决定，严禁直接重放点击或输入；`PROCESS_QUERY_FAILED` 是进程查询工具失败，不等于应用没在跑。
- `DRIVER_ACCEPTED` 或工具返回成功只表示动作已发出，不代表业务成功：每次状态变更后回读页面。
- `get_subtree`、`get_node`、`get_ancestors`、`search_nodes` 走快照离线数据，不带 `device_token`；限定目标节点与所需字段，不整棵粘贴。
- `take_screenshot` 只把 PNG 落到宿主并回路径，不回像素内容，不得声称已看截图。

