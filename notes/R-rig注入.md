---
priority: 22
entry: true
summary: 追问与历史注入的时效
date: 2026-12-03
---

# rig 注入

- **管什么**：rig 循环里追问与进度块怎么进模型、为什么必须每边界重放、改注入要连带改哪几处。上下文来源见 `R-提示词组装`。
- **现在到哪**：机理按 rig 0.47.1 源码核实：`rig-agent-0.47.1/src/agent/hook.rs:293`、`rig-agent-0.47.1/src/run/patch.rs:45`、`rig-agent-0.47.1/src/run/prepare.rs:209`（在 cargo registry，不在本仓库）。
- **下一步**：无。

## 1 机制

1. `on_completion_call` hook 在每次模型调用前触发，事件带完整 history（`CompletionCallEvent { prompt, history, turn }`）。
2. `RequestPatch::history` **非粘性**：整轮请求历史被整体替换，只在被应用的那次调用生效。
3. 注入的消息必须存 Scratchpad，此后每个边界重放，直到 run settle；否则后续步骤会「忘」掉追问。
4. settle 后把注入消息 append 进 `hist.json`，否则下一轮对话历史缺失该追问。
5. 注入在「下一个模型调用边界」生效，单次生成内部不可插话；长工具步要等它跑完。追问是上下文，不是强制指令。

## 2 改动检查单

1. 只改文本 → 改 `agents/*.md` 或 `R-` 的 summary，重启生效。
2. 改人格/职责 → 同时看 `rig_loop.rs` 与 `llm.rs` 两处。
3. 改工具行为 → `tools/*.rs` 的 description 与 `agents/tool-graph.md` 同步。
4. 改注入 → hook、Scratchpad 重放、`hist.json` 回写三处同改；只改一处会丢追问。
5. 新增恒空函数不要留着，现存四个 stub 是历史包袱。

## 来源

2026-12-01 原「prompt 组装与注入」篇；2026-12-04 按概念拆出本篇。
