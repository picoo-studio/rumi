# AIDE 会话直达

把 `mcp.py` 放入已有 AIDE bundle（`<data>/executors/aide/`）。沿用已有 `transport`、`config.json` 和凭据，不要把这些本机私有文件复制进仓库。

会话 lane 通过 bundle 的 MCP 暴露 `list_sessions`、`get_session`、`session_history`。保留 `mcp.script: "mcp.py"`、`mcp.files: ["transport", "config.json"]`；在 bundle `mcp.tools` 和 Hub `mcp.json` 的 AIDE 服务 `tools` 里加齐这三个名字，并在 `permissions.session.allow` 精确允许 `mcp/aide/<工具名>`。不要授权任务 lane。`list_sessions` 默认不显示标题；`get_session` 的 `since` 用上次 `last_seq`，不是历史页号。会话查询不建卡。

其余动作由本机操作者显式确认，不对模型开放。八项动作也可在人机终端直调，参数通过 stdin 传 JSON：

```sh
DATA="$HOME/.rumi"
printf '%s\n' '{"session_id":"SES_123456"}' |
  python3 -B "$DATA/executors/aide/mcp.py" --data-dir "$DATA" --call get
printf '%s\n' '{"title":"新会话"}' |
  python3 -B "$DATA/executors/aide/mcp.py" --data-dir "$DATA" --call create --confirm
```

| `--call` | JSON 参数 |
|---|---|
| `list` | 可选 `page`、`size`、`include_titles` |
| `get` | `session_id`，可选 `since` |
| `history` | `session_id`，可选 `page`、`size` |
| `create` | `title` |
| `upload` | `local_path`，另传 `--workspace /工作区`；最多 20 MiB，拒绝链接、隐藏路径、私有数据 |
| `send` | `session_id`，以及 `text` 或 `attachments`；附件支持 `{"type":"file","path":"..."}`、`{"type":"image","url":"https://..."}`，均可加 `name` |
| `answer` | `session_id`、`text` |
| `stop` | `session_id` |

上传回执的 `attachment` 可直接放进 `send.attachments`。写入回执只确认服务端受理，不表示执行完成或已停止；用 `get` 回读。写入失败或超时时先核对原会话，不自动重发。已关联 Rumi 任务的会话由原任务操作，不从直达入口发信、答题或停止；旧任务适配器与历史不改。

离线测试：`python3 -B -W error -m unittest discover -s integrations/aide`。
