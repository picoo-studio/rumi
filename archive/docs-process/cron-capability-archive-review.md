# cron-capability 存档对照结论与取舍

- 存档：`~/Documents/GitHub/rumi-wt-archive-20261217/fix_cron-machine-and-capability.diff`（10 文件）＋ `fix_cron-machine-and-capability.untracked.tar`（新增 `src/integrations/cron/capability.rs`）。存档保持原样，未删改。
- 基线：`main@30dd3213`。本 worktree HEAD（`53be5991`，本地 main）仅多出 build-slim 合并（`.cargo/config.toml`、`Cargo.toml` profile、`docs/MAINTENANCE.md`）；已用 `git diff 30dd3213..HEAD -- <下列 10 文件>` 验证全部为空，对照结论对两个坐标同时成立。下文行号均指基线版本（改动前）。
- 裁定日期：2026-12-17；执行：copilot（卡 1a2816bb338-188）。

## 总判定

存档的核心诉求（machine 归属不再静默永不触发）**已被 main 以另一套设计覆盖**：

1. `machine` 缺省（空）即本机，不需要填名字（`src/hub/cron.rs:51-55`，测试 `cron_put_defaults_to_local_machine_and_tick_claims_it`，`relay_record_tests.rs:2340`）。存档方案是「空＝永不触发＋create 回填」，main 直接让空值合法，回填不再必要。
2. 本机名候选加入 `hostname -s` 短名（`src/hub/cron.rs:36`，测试 `cron_machine_names_cover_short_hostname`，`relay_record_tests.rs:2509`）。存档的 `.local` 归一化诉求由「全名 hostname＋短名 hostname -s」组合覆盖。
3. 显式名字对不上时不再静默跳过：到点记一条 failed 运行，走 `on_fail` 通知／自动暂停（`src/hub/cron.rs:270-277`、`cron_machine_mismatch` :364-386，测试 `cron_machine_mismatch_records_visible_failure_not_silent_skip`，`relay_record_tests.rs:2400`）。

存档另有两块 main 未覆盖：capability 自描述簇（schema 动作等）与内置归档模板修复。**只移植后者**（真实缺陷），前者不移植（语义与 main 设计相反，见逐文件理由）。

## 逐文件对照（10 文件＋capability.rs）

| # | 文件 | 结论 | 证据与取舍 |
|---|------|------|-----------|
| 1 | `src/agent/tools/cron.rs` | 未覆盖 | main 无 `Schema` 动作（Action 枚举 :60-70、action enum :116），`def` 仍是不透明 object（:119），控制动作缺 from 仍直接报错（:201-203）。**不移植**：schema 动作属 capability 簇（见 #11）；from 回落创建人改变身份输入路径，main 有意在本机身份缺失时报错，归属仍由 Hub `may_manage_cron` 判，非缺陷修复。 |
| 2 | `src/agent/tools/mod.rs` | 未覆盖 | main 预算 `("rumi_cron", 202, 208)`（:1192）、`TOTAL_BUDGET 820`（:1195），与存档 255/268、882 不同。**不移植**：预算数字绑定存档版 DESCRIPTION 文本；main 描述已另写（含「machine 缺省本机」），照搬数字会撞描述预算测试。 |
| 3 | `src/cli/channel/cron.rs` | 未覆盖 | main Action 无 `Schema`（:16-31）。**不移植**：同 #1，capability 簇整体取舍。 |
| 4 | `src/cli/channel/mod.rs` | 未覆盖 | HELP 无 schema（:9）。**不移植**：随 #3。 |
| 5 | `src/hub/cron.rs` | 核心已覆盖；其余未覆盖 | 已覆盖：缺省本机（:51-55）、短名（:36）、对不上显式 failed（:270-277、:364-386）。未覆盖：手动 run/dry 绕过归属＋pin_note（main 仍拒「这条只在「{}」执行，本机不跑」:667-670）；create 的 card.title/goal 必填、machine 回填、不符/空 steps/acceptance 提醒（main `cron_put` :708 起无这些）。**不移植未覆盖部分**：main 测试断言相反语义（`cron_rejects_partial_machine_names` :2317 断言手动被拒），且「缺省本机＋显式不符可见失败」是 main 有意设计；create 必填校验会拒掉 main 现有测试的无 card 建卡路径。套用即回退。 |
| 6 | `src/hub/dispatch/relay_record_tests.rs` | 未覆盖（语义相反） | 存档把 :2317 测试换成「手动不受归属限制」＋「create 回填/必填」，并给 `cron_tool_local` 测试加 card 必填断言；main 保留 :2317 原断言且新增 :2340/:2400/:2509 三个测试钉住新设计。**不移植**：与 main 测试正面冲突。 |
| 7 | `src/integrations/cron/edit.rs` | 未覆盖 | main `list` 行无 machine/machine_ok/machines（:42-56）；`show` 无 machine_ok/machines（:58-62），但返回的完整 def 已含 machine 字段。**不移植**：属 capability 簇的展示增强，非缺陷；show 已能读到 machine。 |
| 8 | `src/integrations/cron/mod.rs` | 未覆盖 | main 无 `capability` 模块、`local_machine_names`/`normalize_machine`/`machine_matches`（grep 为空）；归属比对在 hub 本地（#5）。**不移植**：main 语义已覆盖诉求；引入第二套比对函数会造成归属判断两处真相。 |
| 9 | `src/ledger/archive_clean.rs` | **未覆盖，main 真实缺陷 → 移植（适配）** | main `builtin()` 仍写死 `machine: "Studio"`（:391）且 `card: CardTemplate::default()` 全空（:397）。本机名不含 Studio：内置 daily-archive 装好后每天 03:00 记 failed（#5 的显式异常路径），3 天自动暂停；空 card 让轮次卡没有目标与步骤。**移植**：machine 改空串（按 main 语义「空即本机」，不需要存档的回填机制），card 模板按存档原文补齐（title/goal/scope_note/no_go/acceptance/5 步骤含 dry 标记）；注释适配 main 语义。新增测试 `builtin_template_defaults_to_local_machine_with_full_card`。 |
| 10 | `src/prompts/tools.rs` | 未覆盖 | main cron 提示词（:14-21）已含「machine 缺省本机；dry 只出清单分析不改数据」，与存档文本不同。**不移植**：存档文本断言 main 没有的语义（schema 动作、run/dry 不受 machine 限制、hub 回填、hub 强制 card 必填），照搬会误导模型。 |
| 11 | `src/integrations/cron/capability.rs`（tar 新增） | 未覆盖 | main 无此文件。**不移植**：内容是存档语义的自描述——「machine 为空…自动调度不触发」「手动 run/dry 仍可在本机执行」「省略时 hub 回填」「required_on_create 由 hub 强制」「.local 归一」——逐条与 main 现行设计相反或不存在。原样移植会错误描述 main；按 main 重写等于新做一遍功能开发，超出本卡「存档归属裁定」范围。存档保持原样，留待后续单独立卡。 |

## 基线修复（验收命令的前置，非存档内容）

跑 `cargo test --locked -p rumi` 时发现基线 `30dd3213` 本身有三处坏点，与存档无关、但不修则验收命令无法通过，做最小修复并在此留痕：

1. **`Cargo.lock` 与清单不同步**：`30dd3213` 移除 jieba-rs/english-pos-tagger 时 lock 删改不完整——缺 `adler2`、`aho-corasick` 包条目（regex 依赖），残留 `include-flate`/`zstd` 等 17 个已无引用的包。`--locked` 在干净基线即失败。用 `cargo metadata --offline` 原地同步（+14/−155 行，仅补缺与清残留，无任何既有版本变动）。
2. **`src/client/tui/terminal.rs` E0499**：`abbb93dc` 引入的「光标回输入框」在 `emit_links(self.terminal.backend_mut(), …)`（:182）之后仍用 `completed.area`（:187），而 ratatui 0.29 的 `CompletedFrame` 借用 terminal，基线编译不过。最小修复：`draw` 后先拷贝 `let area = completed.area;`，两处改用拷贝值，行为不变。
3. **`src/agent/rig_loop.rs` 测试未随实现更新**：`30dd3213` 把推理状态改成占位「正在思考中」＋异步短调用补动宾短语（`rig_hook.rs:452-491`），但测试 `streaming_reasoning_reaches_the_session_before_the_final_answer` 仍断言旧前缀「正在思考：」，基线必失败。最小修复：断言与注释对齐已发布行为（占位「正在思考中」），不改实现。

## 验证

- `cargo test --locked -p rumi`：**677 passed; 0 failed; 3 ignored**（lib）＋ bin 0 tests，全绿。
- 移植改动文件：`src/ledger/archive_clean.rs`（builtin 模板＋新增测试 `builtin_template_defaults_to_local_machine_with_full_card`）。
- 基线修复文件：`Cargo.lock`（离线同步，无版本变动）、`src/client/tui/terminal.rs`（area 先拷贝）、`src/agent/rig_loop.rs`（测试断言对齐实现）。
- 提交号见本卡回执；存档目录未做任何删改。