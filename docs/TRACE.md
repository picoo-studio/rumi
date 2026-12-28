# `run --headless --trace` 输出

运行方式：

```sh
rumi run --headless --trace /tmp/t.json -- "消息"
```

终端仍只输出最终答复，trace 是单独的 JSON 文件（失败也写，便于把失败样本算进统计）。

| 字段 | 含义 |
|---|---|
| `model` | 本次用的模型名（`MAGPIE_MODEL` / `llm.json`） |
| `ok` / `error` | 是否成功；失败时 `error` 是失败原因 |
| `wall_ms` | 端到端耗时（发出到拿到最终答复） |
| `ttfb_ms` | 首个正文字符到达的时刻（`null` = 没产出正文） |
| `calls` | 模型调用次数（含 run 内多轮工具调用；一次工具往返 = 一次调用） |
| `model_ms` | 这些模型调用的累计耗时；`wall_ms - model_ms` 才是本地工具与调度开销 |
| `clipped_calls` | 触发上下文裁剪的模型调用次数 |
| `prefix_tokens` | 最后一次提交的历史估算（不含 preamble 与工具定义） |
| `input_tokens` / `output_tokens` | provider 实报 token 之和（空载基线：preamble + 7 个工具定义 ≈ 1900 input tokens） |
| `prompt_chars` | 本轮用户消息的字数 |
| `output_chars` | 答复字数 |
| `retried` | 整轮重试次数（`ECONNRESET` 之类） |
| `tools` | 每个已完成工具的 `name` / `ms` / `error` |

读法：`model_ms / calls` 是单请求平均延迟，`input_tokens / calls` 是平均前缀，两者一起涨说明历史在变长而不是模型变慢；`wall_ms` 远大于 `model_ms` 时瓶颈在工具或重试。
