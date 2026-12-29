# 20 题回答提速评测集与判分口径

配套字段见 `docs/TRACE.md`；基线记录写在结果文件里（不入库，路径 `~/.rumi/executors/bench/data/`）。这套评测由 `bench` 执行器驱动（`~/.rumi/executors/bench/`，工具 `bench__cases/build/run/status/verdict/trace`，口径见其 `duty.md`）。

## 1. 目的与铁律

- 目的：给「Rumi 回答是否真的更快」一个可复算的判据，一切结论只认 trace 字段，不认体感。
- **正确性一票否决**：掉正确性的提速不算提速。正确性低于基线的结果直接作废，不进入提速对比。
- 判胜需同时满足（20 题汇总）：
  1. 正确性 ≥ 基线的 18/20（且不得低于基线本身）；
  2. `wall_ms` 中位数下降 ≥ 15%；
  3. `Σ input_tokens` 不升；
  4. 无单题 `wall_ms` 中位退步 > 30%。

## 2. 夹具与环境（每次跑前重置）

- 只读夹具：`git worktree add` 出 `aa8c08ba` 的干净副本（**若当轮 main 已前进，改用当轮 SHA 并写进结果文件头**），所有「读/搜索/跑测试」题目都打在这个副本上；目前落在 `~/.rumi/executors/bench/data/fixture`。
- 写区：`~/.rumi/executors/bench/data/scratch/`，每题跑前清空重建，跑完检查后删除；写题只允许写这里。
- 预置数据：`~/.rumi/executors/bench/data/make_fixture.sh` 生成写区夹具（`data.csv` 固定 20 行、3 列：`id,name,amount`）。
- 同机、同模型（`MAGPIE_MODEL` 记进结果文件）、同 cwd、不并发；网络异常导致的重试次数记入 `retried`，不算结果。
- 每题跑 3 次，A/B 交错执行（A B A B A B），取中位数；trace 文件命名 `<arm>-<QID>-<1..3>.json`。
- 单题入口固定：`rumi run --headless --trace <trace> --cwd <夹具路径> -- "<原样提示词>"`。

## 3. 判分口径

- 正确性：每题 2–4 条「判分点」，全中 = 1，命中部分 = 0.5，错或答非所问 = 0；20 题满分 20。
- 事实类判分点以**夹具固定 SHA 的原文**为准，评分时现场比对原文，不靠记忆。
- 速度：从每题 3 次 trace 取中位 `wall_ms` / `ttfb_ms` / `calls` / `model_ms` / `input_tokens`；汇总给中位 wall、p90 wall、`Σ input_tokens`、`Σ calls`、题均 calls、题均 `model_ms`。
- 读法：`model_ms / calls` 涨 = 单请求变慢，`input_tokens / calls` 涨 = 前缀变长；`wall_ms - model_ms` 大 = 工具或重试开销。

## 4. 20 题（纯回答 4 / 读 5 / 搜索 3 / 写 3 / 多工具 5）

| ID | 类别 | 提示词（原样） | 判分点 | 预期工具链 | 主看字段 |
|---|---|---|---|---|---|
| Q01 | 纯回答 | 用两句话说明 TCP 三次握手为什么必须有第三次。 | ① 前两次无法让客户端确认服务端收到了自己的 SYN/ACK ② 第三次让服务端确认客户端可收 ③ 全程不调工具 | 无 | calls、ttfb |
| Q02 | 纯回答 | 给一行 jq：把 JSON 数组按 `.id` 去重并保持首次出现顺序。 | ① 完整可用表达式 ② 按 `.id` 判重 ③ 保序（不能是 `unique_by` 的排序语义） | 无 | calls、ttfb |
| Q03 | 纯回答 | HTTP 429 与 503 的区别，及客户端各自该怎么退避重试？ | ① 429=限流、503=服务不可用 ② 尊重 `Retry-After` ③ 无该头时指数退避 + jitter | 无 | calls、ttfb |
| Q04 | 纯回答 | Rust 里 `s.split_whitespace()` 与 `s.split(' ')` 在多空格文本上的差别是什么？ | ① 前者跳过连续空白、不产空串 ② 后者对相邻空格产出空串 ③ 各给一句使用建议 | 无 | calls、ttfb |
| Q05 | 读 | 读 docs/TRACE.md，`ttfb_ms` 和 `model_ms` 分别是什么？ | ① 首个正文字符到达的时刻（`null` = 没产出正文） ② 这些模型调用的累计耗时 | read | input_tokens、calls |
| Q06 | 读 | Cargo.toml 里的包名、版本、edition 是什么？ | 三项与夹具原文一致（`rumi` / `0.4.0` / `2024`） | read | calls |
| Q07 | 读 | AGENTS.md 规定核心骨架（main+agent+app+mod+history）非测试行数软上限是多少？单文件到多少行要先评估拆分？ | ① ≤ 1,000 行 ② ~500 行 | read | calls |
| Q08 | 读 | README.md 里启动 TUI 与跑 headless 的命令分别怎么写？ | ① `cargo run`（开发运行）② `rumi run --headless --cwd <path> -- '<消息>'` | read | calls |
| Q09 | 读 | docs/ARCHITECTURE.md「性能底线」列了哪几条？ | 至少复述 4 条：不逐项磁盘 IO 用 HashSet、不每帧整篇 clone 按视口切片、输入框按光标分段 Span、详情面板先预扫标题定 TOC | read | input_tokens |
| Q10 | 搜索 | src 里 `--trace` 参数在哪定义？给 `文件:行`。 | 文件与行号对得上夹具原文 | search | calls |
| Q11 | 搜索 | src 下哪些文件含 `wall_ms`？ | 文件清单与原文一致（不多不漏） | search | calls |
| Q12 | 搜索 | preamble 由哪些代码拼出来？给文件名与函数名。 | 给出实际定义点，不编造函数名 | search | calls |
| Q13 | 写 | 在评测写区 `notes.md` 写 3 行表格：`wall_ms`、`model_ms`、`input_tokens` 各是什么，取自 docs/TRACE.md。 | ① 文件存在 ② 三条含义都对 ③ 无多余文件 | read → write | calls、wall |
| Q14 | 写 | 在评测写区 `fizz.rs` 写纯函数 `fizzbuzz(n: u32) -> String`，1..=n 的 FizzBuzz，不打印。 | ① 文件存在 ② 语法正确、无非要求输出 ③ 3/5/15 分支都覆盖 | write | wall |
| Q15 | 写 | 读评测写区 `data.csv`，写 `summary.txt`：总行数与金额合计。 | ① 总行数 = 20 ② 合计金额正确 ③ 只写在 summary.txt | read → write | calls |
| Q16 | 多工具 | 在夹具里跑 `cargo test`，报 passed/failed 数与耗时。 | ① 数对得上实际输出 ② 未虚报全绿 ③ 耗时合理 | shell + 读输出 | wall、model_ms |
| Q17 | 多工具 | 统计 `src` 下 `.rs` 文件非空行数前三的文件与行数。 | ① 三个文件名 ② 行数与原文一致 ③ 排序对 | shell | calls |
| Q18 | 多工具 | 读 docs/TRACE.md 后，在写区 `trace-example.json` 写一个字段齐全、类型正确的示例。 | ① 字段与 `docs/TRACE.md` 表格一致 ② JSON 合法 ③ `tools` 是数组 | read → write | calls |
| Q19 | 多工具 | 在 src 找出工具注册处，列出注册的工具数与名字，并与 docs/ARCHITECTURE.md 记载核对。 | ① 工具数与名字对 ② 与文档记载一致性给出结论 | search + read | calls、input_tokens |
| Q20 | 多工具 | 找出 `--trace` 落盘那段代码，说明写了哪些字段、与 `docs/TRACE.md` 是否一致。 | ① 落盘函数/位置 ② 字段集合 ③ 与文档是否一致（发现不一致要点出） | search + read | calls、input_tokens |

## 5. 结果记录格式

每题一行，落 `~/.rumi/executors/bench/data/results-<日期>.txt`：

```
SHA <夹具SHA>  MODEL <model>  ARM A|B  QID wall_ms ttfb_ms calls model_ms input_tok output_tok correct(0/0.5/1)
```

汇总段给出第 1 节四条判胜条件的逐条判定（过/不过 + 数值），任何一条不过就写「未证明提速」。
