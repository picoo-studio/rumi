# AIDE 会话直达

把 `mcp.py` 放入已有 AIDE bundle（`<data>/executors/aide/`）。沿用已有 `transport`、`config.json` 和凭据，不要把这些本机私有文件复制进仓库。

会话 lane 通过 bundle 的 MCP 暴露 `list_sessions`、`get_session`、`session_history`。保留 `mcp.script: "mcp.py"`、`mcp.files: ["transport", "config.json"]`；在 bundle `mcp.tools` 和 Hub `mcp.json` 的 AIDE 服务 `tools` 里加齐这三个名字，并在 `permissions.session.allow` 精确允许 `mcp/aide/<工具名>`。不要授权任务 lane。`list_sessions` 默认不显示标题；`get_session` 的 `since` 用上次 `last_seq`，不是历史页号。会话查询不建卡。

工作区主人可直接说「给 SES_123456 发 test」。明确给出唯一会话号和正文即可；正文放句首、句尾或引号内。Hub 只做一次语义识别，直接发往原会话，不额外查询、不建卡、不创建 AIDE 会话。也可用不经过模型的显式命令：

```text
@aide /send {"session_id":"SES_123456","text":"test"}
```

配置 `executor.json` 的 `session_commands.send` 为固定 argv：

```json
{
  "session_reply_prefix": "SES_",
  "session_commands": {
    "send": ["/absolute/path/python3", "-B", "/absolute/data/executors/aide/mcp.py",
             "--data-dir", "/absolute/data", "--call", "send", "--confirm"]
  }
}
```

`session_reply_prefix` 只识别会话号（前缀加数字），不根据关键词判定是否发送。省略它则只接受显式命令。登记 `session_commands` 的执行器不能派卡；自然语言只允许工作区主人发送原文，不向模型开放任意写工具。保留三项只读 MCP 配置，移除旧任务 `adapter` 入口。未登记的写操作仍由本机操作者显式确认。八项动作也可在人机终端直调，参数通过 stdin 传 JSON：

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

上传回执的 `attachment` 可直接放进 `send.attachments`。写入回执只确认服务端受理，不表示执行完成或已停止；用 `get` 回读。写入失败或超时时先核对原会话，不自动重发。直达入口不接管已关联 Rumi 任务的会话；保留原任务历史。

离线测试：`python3 -B -W error -m unittest discover -s integrations/aide`。
