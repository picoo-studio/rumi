### AIDE 占位等待

- 本节是 max-restaurant 等待规则的仓库源。发布时，将本文件链接到数据目录 `agents/max-restaurant-wait.md`，将 `scripts/max-aide-wait.mjs` 链接到同一数据目录 `evidence/tools/max-aide-wait.mjs`；路径从当前仓库根目录和实际数据目录解析，不复制脚本、不写死家目录。已有入口须先核对，不能覆盖独有修改。规则下次加载生效；不自动重启 Hub/TUI。
- 等待调用仓库脚本，单次工具调用占位等到有效回复、问题、失败或总时限，不用多轮模型调用计时、不用 webhook 让位，不另开等待子任务。脚本入口可通过 `rumi evidence tools` 定向查找，符号链接指向仓库版本；自定义数据目录须传给 `rumi evidence --data DIR tools`。
- 调用格式为 `node <已解析的仓库脚本路径> '<JSON>'`。JSON 必填 `session_id`、`server`（现有 MCP 配置服务名）、`since`（当前 last_seq）、`timeout_ms`（总时限）、`intervals_ms`（正数递增退避间隔数组，末项重复）；按任务预算显式填写，不使用业务标识、固定间隔或默认时限。必要时附 `env`、`tenant_code`。
- MCP 配置从 `COPILOT_MCP_CONFIG` 或 `RUMI_DATA/mcp.json` 获取；未指定数据目录时使用当前用户 `.rumi/mcp.json`。地址、凭据仅从配置读取，不输出配置、请求头或原始错误。
- 仅 `effective_state=IDLE`、历史已到齐且 `last_ai_message` 含非空正文（不等于“工具调用执行已完成”）时返回 `decision=ready`。IDLE + 空消息 + 工具完成仍继续等；RUNNING、未知状态和历史未齐也继续等。只读 last_seq 后的新事件，禁止游标倒退。
- 总时限覆盖配置读取、初始化、请求和休眠。超限返回非零退出码及 `decision=blocked`、具体原因和等待统计；保留原 task_id、核对表和未验证结果，不自动续等、重发写操作、停止或删除会话。桥业务错误、无效参数和响应同样非零退出，不当成成功。
- `pending_question` 返回 blocked 并保留完整问题；只把用户明确答案传给 `answer_aide_question`。ERROR/STOPPED/CANCELLED 不算完成。有效回复也不是产品验收，仍按原验收标准验证。
- 脚本一次等待只输出最终 JSON，含 `elapsed_ms`、`polls`、`last_seq`。现有内建等待及直接 `get_aide_session` 轮询在步骤区按会话合并一行并显示已等时长/次数；不逐次播报，不因单次工具成功标记会话完成。
