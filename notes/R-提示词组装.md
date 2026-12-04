---
priority: 27
entry: true
summary: 模型上下文的拼装与降级
date: 2026-12-01
commit: fa2e073
---

# prompt 组装

- **管什么**：模型上下文从哪些文件、哪些函数进来。改注入机制见 `R-rig注入`。
- **现在到哪**：按 `fa2e073` 复核（2026-12-04），共 16 个源文件；改代码后要复核行号。
- **下一步**：改 prompt 前先按下表定位再动手，不凭记忆改。

## 一、Markdown 入口（改文本不用编译，但要重启/重读）

| 文件 | 进入方式 |
|---|---|
| `agents/rumi.md` | 双通道：`rig_loop.rs:47` 编译期 `include_str!` 嵌入 `RIG_PREAMBLE`；同时 `agent/mod.rs::init_agent` 把仓库 `agents/*.md` symlink 到 `{data}/agents/`，`backends.rs::duty()` 运行时读本地副本（缺了从权威 git 恢复）。本地改 rumi.md 对 rig 路径无效，必须重新编译。`## 可用模型` 段不在这里，由 `agent/model_catalog.rs` 每次 run 现拉注入 |
| `agents/tool-graph.md` | 不进 system prompt。rumi.md 用相对链接指它，模型自己 read。主表只留路由与短判据（6.9KB，测试卡 8KB 上限），细则拆到 `tool-graph-{devices,mind,android,trace}.md` 按需读；`init_agent` 把 `agents/*.md` 全 symlink 到 `{data}/agents/`，`DEFAULT_TOOL_GRAPH` 仅测试用 |
| `{data}/notes/R-*.md` | `agent/rule_notes.rs` 从笔记目录现读，只取写了 frontmatter `summary:` 的篇（没写＝纯概念篇，不进开场，不回退正文首段），按 `priority:` 降序（缺省 0、非数字按 0、同值按名），总量受 `rule_notes_preamble_max_chars`（默认 2400）截断，单条上限 `SUMMARY_MAX_CHARS = 80`，丢条时块尾写「另有 N 条未展示」 |

## 二、system prompt 组装（3 处，内容不一致）

| 位置 | 组成 | 备注 |
|---|---|---|
| `agent/rig_loop.rs:46` `RIG_PREAMBLE` + `session_preamble()` | 人格句 + **rumi.md 全文** + 规则笔记块 | 完整路径，rig 循环用 |
| `agent/llm.rs:1621` `run_gateway_turn()` | 人格句 + 规则笔记块 | **不含 rumi.md，也不含 tool-graph 指引**；`enable_rig_loop=false` 走这里，模型没有职责文档 |
| `agent/rig_memory.rs:636` | rig crate 的 `SUMMARIZATION_SYSTEM_PROMPT` + 摘要用 user | 压缩摘要专用 |

- 人格句自 2026-12-02 起是 `rig_loop.rs:44` 的 `PREAMBLE_LINE` 单一常量，两条路径共用（`llm.rs:1683` 引用）；改它要重编译。
- gateway 路径缺 duty 文档，是两套 system 的实质差异，**但不能简单补上**：该路径 payload（`local_model.rs:361`）只有 `model/messages/stream/temperature/chat_template_kwargs`，**没有 `tools` 字段**；rumi.md 里可执行的条目大半指向工具，注进去等于教模型承诺做不到的事。要补先给工具，或另写只含决策与沟通的 `rumi-gateway.md` 并加断言防漂移。

## 三、三路径能力差异（2026-12-02 核实）

| 路径 | 触发 | system 内容 | 工具 |
|---|---|---|---|
| rig 循环 | `enable_rig_loop=true` 且有 gateway 配置 | `PREAMBLE_LINE` + rumi.md 全文 + 规则摘要 | 有（`allow_tools` 且非 foreground） |
| gateway 单发 | `enable_rig_loop=false`（代码默认，`local_model.rs:177`） | `PREAMBLE_LINE` + 规则摘要 | **无** |
| CLI 引擎 | 无 gateway 配置 | 交外部 CLI，`agents/*.md` 走 `{data}/agents/` symlink | 外部 CLI 决定 |

风险在默认值：字段缺失就静默退到无工具路径，不报错不告警，只表现为「今天不守两行式、还乱承诺」。降级应当可见。

## 四、user prompt 片段（11 处，3 处已退化为恒空）

| 位置 | 作用 | 状态 |
|---|---|---|
| `llm.rs:332` `prompt_for` | 频道/私信上下文 + 最近 8 条 + 当前消息 | 生效 |
| `client/mention.rs:51` `prompt_text` | 剥 @mention | 生效 |
| `client/execution.rs:592` `bot_prompt` | 组 job → prompt_for | 生效 |
| `client/execution.rs:413` `insert_before_ask` | 在「当前消息」前插块 | 生效 |
| `client/execution.rs:261` `pin_prior` | 上一轮进度块 | 恒返回空 |
| `client/execution.rs:614` `with_log` | 附日志摘录 | 入口在，下游恒空 |
| `dispatch_log/control.rs:484` `resume_prompt` | 续跑提示 | 只拼 goal + last |
| `hub/jobs.rs:4453` `handoff_prompt` | 交接全文 | 只返 task |
| `task_ops.rs:245` `ContinueRequest::prompt` | 上轮结论 + 用户这句 | 生效 |
| `agent/archive.rs:280` `prompt_note` | 上轮摘要进提示 | 恒返回空 |
| `dispatch_log/health.rs:200` `digest` | 自愈复盘正文，含 5 项归因维度 | 生效 |

## 五、工具描述（也是模型可见的 prompt，11 个实现）

`src/agent/tools/`：`task.rs`、`bot.rs`、`note.rs`、`plan.rs`、`cron.rs`、`aide.rs`(2)、`list.rs`、`reach.rs`，加 `mod.rs` 的 `scoped_tool_description`、`shell_tool_description`。`devices.rs`、`tailscale.rs` 无描述。

## 来源

2026-12-01 盘点；2026-12-03 补注入门禁；2026-12-04 按 `fa2e073` 复核行号（六处 +2～+16 漂移）。
