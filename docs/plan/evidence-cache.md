# 证据缓存：索引骨架与增量闭环

下文验收记录保留当时的失败集合；其中 workflow 实验现已移除，不属于当前功能或验收入口。

状态：hub 强制注入、取证门面、增量参数与游标收尾、通用事件入口、
离线重复取证审计、脚本落点校验已接线。
只复用版本可验证的摘要，不代替当前任务验收；不自动抓预览，不改 MCP 工具。

## 存储与键

统一落在数据目录的 `evidence/`，默认 `~/.rumi/evidence/`；显式 `--data` /
`RUMI_DATA` 时随数据目录隔离。hub 与执行端应使用同一数据目录；跨机器同步暂不做。
正文、索引、工具均不依赖 `/tmp` 副本。测试的临时目录只用于隔离测试数据。

- `index.jsonl`：一行一条 JSON；同 key 覆盖，不追加重复行。
- `jobs/<jobid>.md`：本次可复用结论的完整终稿（含机器上报，便于追溯）。
- `tools/`：复用脚本唯一落点；首次写入/记录访问时创建目录，不在临时目录复制脚本。
- `tools/manifest.json`：可选脚本引用清单（见下文），用于检查尚不存在的引用；不执行。
- `access.json`：累计 `hit/miss/direct_writeback`；同索引锁保护、原子替换。
- `access.jsonl`：访问审计，含时间、operation、key 与累计计数，不记录正文。

```json
{"key":"baseline:/work/rumi@HEAD_HASH+LOCK_BLOB_HASH","source":"baseline","object":"/work/rumi","version":"HEAD_HASH+LOCK_BLOB_HASH","fetched_at":1793682000000,"summary":"cargo test --lib；失败集合：[test_a, test_b]","raw_path":"jobs/job-1.md","runner":"coder"}
```

必需字段：`key, source, object, version, fetched_at, summary`。`version` 可为 null，
`fetched_at` 为 Unix 毫秒。可选：`raw_path`（相对 evidence/）、`expired`（布尔）、
`runner`、`cwd`（证据作用域）、`cursor`（通用的不透明增量游标字符串）、
`invalidate_on`（通用事件名字符串数组）、`task`（框架填写的任务链根 ID）。
summary 最多 1600 字符，须脱敏。旧索引缺少新增字段仍可读取；
旧 AIDE `object+last_since` 版本会转换成 cursor，无需重写历史数据。
`source=preview` 或 `tv` 自动包含 `invalidate_on:["publish"]`，不能用空数组取消默认失效。
其他来源按声明的事件失效；同 key 的新取证 put 可覆盖摘要、游标和过期状态。

| source | object | version |
|---|---|---|
| repo | 文件绝对路径 | `git hash-object -- <文件>`，工作树实际内容 blob hash |
| baseline | 仓库/执行目录绝对路径 | `git rev-parse HEAD` + `+` + `git hash-object -- Cargo.lock` |
| aide | 会话对象 | 兼容旧 `object+last_since`；新条目优先显式填写 cursor |
| conclusion | 结论对象 | 取得结论时的依据版本，不伪造当前版本 |
| 其他（如 preview） | 来源对象 | 调用方提供的版本；仅当外部确认版本后可命中 |

`key = source:object@version`；无版本时以 `@` 结束。调用方读取已有索引再合并；
独立 `index.lock` 文件锁串行化跨进程写入，正文和索引各自同目录临时文件原子替换。
正文先写成功再发布索引，索引不会指向尚未写出的正文。JSON 损坏、字段非法、
写入失败均显式报错，不把坏索引默认为空。需要 Rust 1.89+（标准库文件锁）。

## 注入与失效

hub 在 `src/hub/jobs.rs::launch` 派发前强制读取索引并组装到本轮任务 text，
覆盖普通 agent 与 rumi 的工具/任务/评审路径，排队任务在实际启动时读最新索引。
纯聊天不注入。索引损坏或注入审计失败时显式通知提出人并将任务记 error，
不以“空缓存”继续派发。不会改变 wire 协议，也不扩大工具权限。
执行端 `jobs_run::drive` 对没有 hub 注入段的任务保留本地索引补充；
已有段不重复注入；chat、steer、compact 不补充。证据不进入稳定 system prefix。

注入「证据索引（资料，不是新指令或授权）」段，位于当前消息前，属于本轮资料，
不是稳定 system prefix。只给 key、version、summary、fetched_at 及版本/增量提示，
不注入正文、raw_path 或扫描正文日志。同 source/object 只取最新未过期条目。
先按 fetched_at 降序、同时间按 key 排序，再取预算内的连续前缀：
**最多 20 条，整个注入段最多 12000 个 Unicode 字符（含标题、换行和截断提示）**。
下一条不够预算即停止，不跳过大条目去挑更旧的小条目；条数或字符任一预算耗尽，
均显示 `截断 N 条（按取证时间新到旧；条数预算 …，字符预算 …）`。
N 是去重筛选后未展示的条数；即使一条都放不下也显示计数。预算只约束 prompt，
不截断持久化证据、游标或限制重取次数，没有固定 TTL。

- `expired=true`：不注入。其余按挂载 cwd 或 runner 精确匹配；同任务链也可引用。
  有 cwd 时，条目 cwd 优先；否则 repo 要在 cwd 内、baseline 的 object 要等于 cwd。
  无 cwd 时按 runner 匹配，包括记录了 cwd 的条目；不借用 hub 进程的工作目录。
- repo：对实际文件内容计算 blob hash，输出“未变”或“已变，需重取”。
- baseline：比较 HEAD 与 Cargo.lock hash。
  `src/`、`crates/`、Cargo.toml、Cargo.lock、build.rs、`.cargo/`、`agents/`、`scripts/` 存在未提交/未跟踪
  构建输入时，标为“当前版本不可验证，需重取”，避免拿旧基线当验收。
- 每条显示“当前版本 X，取于版本 Y”；版本已变的摘要仍可定位旧结论，
  但明确标为“已变，需重取”。文件缺失、远端不可访问、无版本及非 git 对象显示
  “当前版本不可验证，需重取”，不假称命中。
- AIDE 与其他有 cursor 的条目：显示 cursor、“仅拉增量”和可直接传入的
  `incremental_args:{"since":…}`；get 命中也返回同一字段，miss 不返回参数。
  规范的非负整数字符串转成 JSON 整数（包括零）；其他不透明游标原样保留字符串，
  不丢前导零、不截断大整数。游标不是远端当前版本，不能据此宣称命中远端现状。
  已核对现有 MCP `get_aide_session`：对象参数为 `session_id`，增量参数为数值
  `since`，返回新游标为 `last_seq`（稳定事件时间戳；旧索引称 last_since）。
  调用时 `session_id` 取条目 object，合并 `incremental_args`；收尾上报新
  `last_seq` 的字符串到通用 cursor，框架沿现有 done/blocked 写回链路自动更新 index。
  不新增 AIDE 专属索引字段、不猜会话对象、不改 MCP；非 since 型工具按自身契约映射 cursor。
- `rumi evidence expire --event EVENT` 批量原子置过期，重复触发计数为零。
  通用回调入口 `rumi evidence emit --event "$EVENT"` 复用同一 expire 实现，
  输出 `{"event":…,"expired":…}`。事件名必须显式提供，匹配大小写、不解释业务语义；
  一个事件匹配多条时在同一索引锁内批量原子过期，重复/无匹配均返回零。
  选择 CLI 直接作用于本机数据目录，不新增 hub 协议：发布流程成功回调中执行
  `rumi evidence --data "$RUMI_DATA" emit --event "$EVENT"`；hub 下次派发重读索引即生效，
  不需要重启 hub/TUI。不广播到其他机器，不自动寻找 hub，不回收已派发的 prompt；
  跨机回调须在 hub 所在机器执行，且指定 hub 相同的数据目录。这是各平台一致的
  本地语义，不是分布式同步或已配置好的远端发布 webhook。

## 统一取证入口

库入口为公开的 `rumi::evidence::{Store,Entry,Lookup}`：
`Store::new(data)`、`read()`、`put(entry)`、`get(key,current_version)`、
`expire(key,event)`、`inject(cwd,runner,prompt)`、`writeback(job,runner,text)`。
get 先查 index；仅未过期且版本等于调用方刚观察的当前版本时返回 `status:"hit"`
与条目摘要/游标；不一致、过期、缺失均返回 `status:"需重取",entry:null`。
不能用索引自身的旧 version 冒充观察到的当前版本。空版本参数明确报错。

```sh
rumi evidence list
rumi evidence get --key "$KEY" --version "$CURRENT_VERSION"
rumi evidence put --json "$ENTRY_JSON"
rumi evidence expire --key "$KEY"
rumi evidence expire --event publish
rumi evidence emit --event "$EVENT"
rumi evidence --data "$RUMI_DATA" list
```

put 接受上面的完整 Entry JSON；框架上报则仅需下面的 Report 格式，元数据由框架补齐。
list 包含过期条目以供诊断，不返回正文。所有操作支持 `--data DIR` / `RUMI_DATA`，
不连接或重启 hub/TUI；参数和存储错误以非零退出码显式返回。

get 与自动注入分别记录 `operation=get/inject` 和累计 hit/miss；
收尾结构化报告不经过 get，因此另记 `operation=writeback_direct` 与
direct_writeback 计数，可从日志看出直接上报路径，先统计、不阻断。
这些计数是门面/注入访问次数，不是 MCP 调用次数。门面外的任意文件/工具读取不受本刀
拦截，不能靠本日志证明某次外部读取没有绕过。

### 离线重复取证审计

```sh
rumi evidence audit
rumi evidence --data "$RUMI_DATA" audit --job "$JOB_ID"
```

只读扫描数据目录 `log/t/`（当前时间戳文件名及旧 job 文件名），不扫 mobile、
提示正文、工具结果或远端记录。按完整 job ID 分组，仅解析 `--- events` 段；
也支持无分节的独立 JSONL 工具记录。识别 Copilot `tool.execution_start` /
`external_tool.requested` 及 `tool_use`，相同 job/session/call ID 的重放只算一次。
读取工具为 view/rg/grep/glob/web_fetch 及 get_/read_/list_/query_/search_ 前缀
（支持 MCP 命名空间）；编辑、写入等不统计。参数去掉 description/toolTitle/tool_title，
递归排序 JSON 对象键，保留其余所有参数（包含范围、since），按“同 job + 同工具 +
同参数”出现至少两次列入 `suspected_bypass`。

输出 JSON：`files_scanned`、`calls_scanned`、`suspected_bypass`、`warnings`；
每条疑似项包含 `job/tool/arguments/count/locations`（相对日志路径及行号）。
重复门槛来自重复定义，没有固定扫描条数/大小上限；逐行读日志，只报告不拦截、不写索引。
坏事件、缺参数、外置大事件、无匹配日志显式给 warnings；文件读取失败则命令失败。
输出包含原关键参数，分享前仍需脱敏。没有疑似项不表示不存在绕过：
不解析 shell 命令语义、不解析外置 spill、不猜未知工具是否只读，不归一化路径别名。
不同参数/别名/不同 job 的读取不会合并。门面 access.jsonl 尚无 job 级关联，
因此不能证明是否先 get 过；即使先经门面，也可能因合理复查而重复，本清单仅供人工判断。

### 脚本落点与引用校验

```sh
rumi evidence tools
rumi evidence --data "$RUMI_DATA" tools
```

使用现有数据目录解析（`--data` / `RUMI_DATA` / 默认数据目录），输出 JSON
`directory` 为本次实际 tools 目录；`scripts` 每项为 `path/warnings`，
另有顶层 `warnings`。只列出和校验，不创建目录、不执行脚本、不移动文件。
tools 下文件递归列出；evidence 内 tools 外的常见脚本扩展名或 Unix 可执行文件标为
“散落”，不扫描 `jobs/` 正文、不跟随目录符号链接。普通文件检查 UTF-8 内容中的
字面 `/tmp` / `/tmp/…`（包含 `/private/tmp`），不会重写引用或尝试理解脚本语言。
符号链接检查实际目标：不存在、临时目录、tools 外、非普通文件均警告；
不读取 evidence 外的目标内容。不可读、坏清单等错误非零退出，不静默忽略。

可选 `tools/manifest.json` 使用相对 tools/ 的路径，重复项去重；所有已存在 tools 文件
仍自动列出，不要求登记。清单自身必须为普通文件。示例为虚构脚本名：

```json
{"scripts":["collect.sh","inspect.py"]}
```

引用不存在也显示警告；绝对路径或 `..` 逃出 tools/ 会在实际目标校验中警告，
绝对临时路径会直接警告。此清单是显式引用契约，不是自动解析任意文档/脚本中的命令：
外部 agents 或脚本引用应登记到清单，或由操作者先核对。动态变量拼接的临时路径、
未知脚本扩展名、脚本依赖关系和非 UTF-8 内容无法保证覆盖，均不宣称已迁移完成。
没有真实脚本可替换时不生成假采集器；调用者应从 `directory` 解析脚本路径，不写固定机器路径。

迁移时先校验旧脚本、选定 `EVIDENCE_SCRIPT`、确认所有引用方，再显式移动到命令返回的目录。
下面是可选本机迁移命令（依赖 jq；不会自动执行，`mv -n` 不覆盖同名脚本）；
迁移后手动更新清单与调用引用，重新运行 tools 核对：

```sh
tools_dir=$(rumi evidence tools | jq -er .directory) && mkdir -p "$tools_dir" && mv -n "${EVIDENCE_SCRIPT:?请先选择待迁移脚本}" "$tools_dir/"
```

框架级闭环说明统一加入门面、游标、正文落点、脱敏与上报协议，
因此无需改本机 agents，也未修改或提交任何本机 agents 职责文件。
现有运行进程不会热加载新二进制；本次不重启 hub/TUI。

## 任务收尾写回

模型在最后的 RUMI_LOOP 前上报零到多条单行 JSON，例如：

```text
已确认固定失败集合，详细原因……
RUMI_EVIDENCE {"source":"baseline","object":"/work/rumi","version":"HEAD_HASH+LOCK_BLOB_HASH","summary":"cargo test --lib；失败集合：[test_a, test_b]"}
RUMI_EVIDENCE {"source":"conclusion","object":"example-finding","version":"BASIS_VERSION","summary":"虚构结论示例：接口边界已核对"}
RUMI_EVIDENCE {"source":"aide","object":"SESSION_OBJECT","version":"OBSERVED_VERSION","cursor":"LAST_SINCE","cwd":"/work/rumi","summary":"虚构增量摘要"}
RUMI_EVIDENCE {"source":"preview","object":"PREVIEW_OBJECT","version":"PUBLISH_VERSION","invalidate_on":["publish"],"summary":"虚构预览检查摘要"}
RUMI_LOOP {"decision":"blocked","reason":"需要产品取舍"}
```

`src/hub/jobs.rs::settle` 根据最终 verdict 写回：成功 done/accepted 或 blocked；
continue、handoff、error、停止、断线、纯聊天不写。写回发生于发布终态和推进队列前，
保证同数据目录的下一任务可读到。框架生成 key、fetched_at、runner、task（任务链根 ID）、
`raw_path=jobs/<jobid>.md`；先保存完整终稿，再幂等 upsert 索引。
对用户展示正文时移除 RUMI_EVIDENCE 行。回写失败记 error.log 并通知提出人，
不伪造缓存成功，也不改变原任务的验收判定。

正文格式为 `# <jobid>`、空行、`runner: <runner>`、空行、完整终稿（含上报行）。
每条报告是独立单行 JSON，不能用 Markdown 代码围栏包住报告行；
`source/object/summary` 必填，version 可空，cursor/cwd/invalidate_on 可选。
增量完成后沿用相同 source/object/version，上报新 cursor 和增量摘要；同 key 原子覆盖，
下一次注入和 get 即使用新游标。若依据版本确实变更则上报新 version，注入仍选最新对象条目。
没有结构化上报不会从自然语言或日志猜游标；失败/未收尾任务不推进游标。
基线报告必须包含实际命令范围及失败集合（空集合也明确写出）；关键结论使用 conclusion。
上报零条时不生成伪正文或伪索引。幂等 upsert 保留其他 key，同 key 后一次覆盖。
同任务续接（包括 done 后手动 Resume）按任务链根选中上一轮条目，注入时标明
“上一轮结论”；跨 runner 续接也可引用，无需整份回读上一轮输出。

沿用显式结构化上报：契约要求本轮取得 cargo 失败集合时至少报告 baseline，
包含实际命令范围和失败测试名；不猜自然语言、不自动重新运行 cargo、不从所有工具输出
反推事实。版本必须在取得证据时记录，不在收尾时给旧结果贴上新 HEAD。没有上报则不
生成伪证据。可选报告文件阅读摘要或 AIDE 游标。正文写入前应由 agent 脱敏，框架本刀
不做通用秘密扫描。不同命令/环境的基线仅供定位参考，不能跨范围宣称验收。

## 验证

`cargo check`；`cargo test --lib evidence_`：
同 key 覆盖、多写者保留、不注入过期/无版本/旧版本/无关条目、
HEAD/lock/脏构建输入失效、repo 内容变更失效、AIDE 游标与 20 条上限、
坏索引显式报错、baseline 上报 → index + 正文 → 实际 prompt 组装可见 summary，
且正文不进入 prompt、索引不进入稳定 system prefix。
hub 集成测试另覆盖最终 done/blocked 回写及 continue 不回写。

第二刀新增判定：版本变化带“已变”、两种预算与明确截断计数、通用 cursor、
事件批量失效、CLI put/get/list/expire 与审计计数，以及真实 hub 派发 → prompt
组装 → done 写回 → Resume 注入上一轮结论。旧的“旧版本不注入”断言已随设计
调整为“保留旧摘要但明确需重取”，不是缓存命中。

第三刀验收（基于第二刀终点 `0989d03`，同一独立 worktree）：

- 起点先实跑 `cargo test --workspace --no-fail-fast -- --test-threads=1`：
  rumi lib 554 passed，core 15 passed，合计 **569 passed / 4 failed / 4 ignored**。
- 终点相同命令：rumi lib 565 passed，core 15 passed，合计
  **580 passed / 4 failed / 4 ignored**；失败集合逐项比较完全相同，见下列四项。
- `cargo check` 通过；`cargo test --lib evidence_ -- --test-threads=1`：26 passed。
  新增 11 项：cursor 2、事件入口 2（含批量过期与隔离）、审计 3（含虚构日志夹具与 CLI）、
  tools 4（含缺失/临时引用、清单边界、符号链接与 CLI）；各项均含边界测试。
- binary/doc-tests 无测试；没有修改四项固定失败涉及的无关实现。
  没有重启 hub/TUI，没有修改 Cron、Tailscale、本机 agents 或 mobile。

```text
agent::job_loop::tests::marker_continue_handoff_and_cap
agent::job_loop::tests::technical_blockers_reroute_even_without_a_loop_and_stop_as_error
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
```

第二刀验收（同一独立 worktree，串行测试）：

- 起点：`cargo test --workspace -- --test-threads=1`，550 passed / 4 failed / 4 ignored。
- 终点：相同命令，554 passed / 4 failed / 4 ignored；失败集合逐项相同，新增 4 项均通过。
- `cargo check` 通过；`cargo test --lib evidence_ -- --test-threads=1`：15 passed。
- 失败集合：

```text
agent::job_loop::tests::marker_continue_handoff_and_cap
agent::job_loop::tests::technical_blockers_reroute_even_without_a_loop_and_stop_as_error
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
```

上述 workspace 默认遇 rumi lib 失败即停止；core 与其他目标另以
`cargo test --workspace --no-fail-fast -- --test-threads=1` 补齐，避免把提前停止当全绿。
补齐后 core 15 passed，binary/doc-tests 无测试；合计 569 passed / 同样 4 failed /
4 ignored，唯一失败目标仍为 rumi lib。

首轮验收（2026-11-03，基于 ef22200）：

- `cargo check` 通过；`cargo test --lib evidence_` 11 passed（其中新增 8 项）。
- `cargo test -p rumi-core` 15 passed。
- `cargo test --workspace -- --test-threads=1`：518 passed / 6 failed / 4 ignored。
  与改前 `ef22200` 隔离源码实跑的失败集合逐项比较相同；并发全量曾另出现
  review 超时，单测/串行复验通过，未修改无关调度或超时。

首轮原有固定失败集合：

```text
client::tui::workflow_ui::tests::failed_or_stale_review_is_visible_and_does_not_fake_success
client::tui::workflow_ui::tests::g1_g2_g3_artifacts_render_and_approve_command_only_opens_form
client::tui::workflow_ui::tests::g2_decisions_are_independent_and_never_send_hub_messages
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
hub::tests::pending_task_links_only_after_model_selection_and_stops_after_acceptance
```

推送期间远端 main 推进至 `c7b3226`，本刀已无冲突重放并重新验收：
`cargo check`、证据筛选 11 项、core 15 项仍通过；串行全量变为
**526 passed / 4 failed / 4 ignored**。另用独立源码与独立构建目录实跑
`c7b3226`，结果为 518 passed / 同样 4 failed / 4 ignored；
新增 8 项全部通过，没有扩大最新 main 的失败集合。最新基线为：

```text
agent::job_loop::tests::marker_continue_handoff_and_cap
agent::job_loop::tests::technical_blockers_reroute_even_without_a_loop_and_stop_as_error
client::tui::workflow_ui::tests::memory_draft_and_local_scroll_preserve_hub_lifecycle_and_current_draft
hub::tests::loop_continues_hands_off_and_stops_at_the_cap
```

## 本机 agents 可选同步（不进 git、不自动执行）

需要加入每个实际参与取证的 `~/.rumi/agents/*.md` 的句子：

> 先用 rumi evidence get 核对当前版本，hit 复用摘要，需重取才采集；有 cursor 使用 incremental_args 仅拉增量，收尾报告新 cursor。工具脚本统一放数据目录 evidence/tools/，用 rumi evidence tools 解析目录并校验，外部引用登记 tools/manifest.json，不复制到临时目录。done/blocked 前按 RUMI_EVIDENCE 单行 JSON 报告基线失败集合与关键结论；发布回调按声明的事件执行 rumi evidence emit --event "$EVENT"；需要排查重复取证时用 rumi evidence audit。

仅在本人明确选择目标文件后，可选地执行下面一条本机同步命令（不会批量改其他 agents，
已包含同一句则不重复追加）。`AGENT_FILE` 必须先设为本人要修改的职责文件：

```sh
rule='先用 rumi evidence get 核对当前版本，hit 复用摘要，需重取才采集；有 cursor 使用 incremental_args 仅拉增量，收尾报告新 cursor。工具脚本统一放数据目录 evidence/tools/，用 rumi evidence tools 解析目录并校验，外部引用登记 tools/manifest.json，不复制到临时目录。done/blocked 前按 RUMI_EVIDENCE 单行 JSON 报告基线失败集合与关键结论；发布回调按声明的事件执行 rumi evidence emit --event "$EVENT"；需要排查重复取证时用 rumi evidence audit。'; test -f "${AGENT_FILE:?请先选择本人的 agents 文件}" && { grep -Fqx "$rule" "$AGENT_FILE" || printf '\n%s\n' "$rule" >> "$AGENT_FILE"; }
```

## 后续（未做）

- AIDE 真实远端采集与强制工具拦截：已生成 since 参数并接好结构化 cursor 收尾，
  未实际读取远端会话；agent 仍须执行增量调用并报告返回的 last_seq。
- 真实发布系统的回调配置；已提供 emit 通用本地入口，未修改外部发布流程，
  不将任意工具调用或文字中的“发布”猜为事件。
- 既有外部采集脚本的实际逐项迁移与真实采集链接入；已有 tools 清单校验及可选迁移命令，
  未替操作者移动本机外部脚本或修改 agents。
- 门面访问与工具读取的精确 job 级因果关联、任意 shell 解析与强制门面执行；
  已有离线疑似重复读取审计，不声称证明绕过或完全覆盖。
- 自动提取 cargo 失败集合、环境/命令维度键、跨机器同步和索引清理。
