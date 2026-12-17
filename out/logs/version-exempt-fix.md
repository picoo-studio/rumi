# 版本号查询命令被安全策略误杀修复报告

- 卡号：1a284258720-2309
- 输入版本：origin/main@ec137f7f
- 修复提交：**634cac75**（`fix(security): 版本查询带尾部重定向/管道不再误判为 TUI 启动`，已 land 进 origin/main）
- 报告提交：见本文件所在提交（修复提交之后单独落盘）

## 缺陷定位

`src/security/perm.rs` 的 `launches_rumi_tui`（原 597 行）。`shell_tokens` 按 `; & | ( )` 拆命令段，
`rumi --version 2>&1 | head -3` 被拆成 `["rumi","--version","2>"]`、`["1"]`、`["head","-3"]` 三段。
第一段里的重定向残片 `2>` 不以 `-` 开头，被 `first_rumi_subcommand` 当成子命令；
`entry_command("2>")` 无匹配 → 整体判为「启动 TUI」拒绝。同时精确版本豁免要求 `tokens.len() == 2`，
带重定向残片后长度为 3，也走不到豁免。

## 改法（patch 级，仅动 perm.rs）

1. `launches_rumi_tui` 在判定前调用新增私有辅助 `without_redirections`：
   - 含 `>`/`<` 的 token 从重定向字符处截断；前缀为空或纯 fd 数字（`2>`、`>`）整体丢弃，
     否则保留前缀（`--version>out` → `--version`）；
   - 操作符未粘连目标时（`>`、`2>`），跳过下一个 token（目标文件名）；
   - 管道段本就由 `shell_tokens` 拆开，不在本函数处理。
2. 豁免与子命令判定全部基于剥离后的命令本体；函数签名、拒绝话术、其余守卫
   （channel/config/executor/notify、hub 重启、kill 核对）均未改动。
3. 裸 `rumi`（含 `rumi 2>&1 | head -3`、`rumi > file`）剥离后仍是裸 `rumi`，照旧拦截。

## 新增单测（src/security/perm.rs tests 模块）

- `version_query_with_redirection_or_pipe_is_not_tui_launch`：
  `rumi --version 2>&1 | head -3`、`rumi -V 2>&1 | head -3`、
  `rumi --version > /tmp/rumi-version.txt`、`rumi --version 2>/dev/null` 均放行。
- `bare_rumi_with_redirection_or_pipe_still_launches_tui`：
  `rumi`、`rumi 2>&1 | head -3`、`rumi > /tmp/rumi-out.txt` 均仍按「不得拉起 TUI」拦截。

修复前先跑新测：误杀例 FAILED（复现缺陷）、拦截例 ok；修复后两测均 ok。

## 验证结果（可在同一提交复跑）

| 命令 | 结果 |
|---|---|
| `cargo test --locked -p rumi --lib security::perm::` | 27 passed; 0 failed |
| `cargo test --locked -p rumi` | exit=0；lib：707 passed; 0 failed; 4 ignored；main：0 tests |

完整测试输出：`out/logs/version-exempt-fix-test.log`（随修复提交 634cac75 落盘）。