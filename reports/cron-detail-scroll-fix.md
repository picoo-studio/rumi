# cron 详情页滚动修复报告

- 任务卡：`1a281faa5e2-2d`
- worktree：`/Users/briefguo/Documents/GitHub/rumi/.worktrees/1a281faa5e2-2d`
- 分支：`task/1a281faa5e2-2d`
- 范围：仅 TUI 客户端侧（`src/client/tui/`），不改协议、不改 hub 侧任务/cron 语义。

## 一、根因

cron 详情页滚不动的直接原因是**滚动上限从未被赋值**，叠加翻页步长取错了高度：

1. `src/client/tui/cron.rs` 的 `State.detail_max`（原第 28 行）只在结构体里声明，从未被写入，恒为 `0`。
   `draw_detail` 调用共用的 `detail::Shell::paint`，而 `Shell::paint`（`detail.rs` 第 105 行）只写
   `ui.tasks.detail_max`（Tasks/Notes 共用的那个），不写 `ui.tasks.cron.detail_max`。
   `detail::scroll_key` 用 `max` 夹取：`PageDown = (scroll + step).min(max)`、`End = max`。
   `max = 0` 时 PageDown/End 全部被夹回 0，详情滚不动。
2. 翻页/滚轮其实**已有通往 cron 详情的通路**，只是都被这个恒 0 的 `max` 废掉了：
   - 键盘 `PageUp/PageDown` 在 `input.rs` 的空臂 `KeyCode::PageUp | KeyCode::PageDown | KeyCode::Esc => {}`
     落空后，会落到第二处 `match` 的 `tasks::scroll_page`，其 cron 分支滚的就是 `cron.detail_scroll`，
     但 `max = cron.detail_max = 0`，且步长用的是整块面板高 `cron.detail.height`（含 footer 与留白），不是真实滚动视口。
   - `Home/End` 在 cron 焦点下走 `cron::key`，同样被 `max = 0` 夹死。
   - 鼠标滚轮 `tasks::wheel` 在指针落于详情区且 `focus == Cron` 时，已经选中
     `(&mut cron.detail_scroll, cron.detail_max)` 这一对，但 `max = 0`，`ScrollDown` 被 `.min(0)` 夹回 0。
     （任务卡提到的「滚轮被映射成 Up/Down」只在 `reassign` 改派浮层分支成立，正常 cron 详情走的是上面的详情滚动分支。）
3. 上下键 `Up/Down` 在到达 cron 分支前被 `tasks::move_selection` 用于切换列表选中项——这是**预期行为**，保留不变。

综上：真正缺陷是 `cron.detail_max` 从未取自实际绘制结果，以及翻页步长用了整块面板高度而非真实滚动视口高度。

## 二、改动文件清单

| 文件 | 改动 |
|---|---|
| `src/client/tui/cron.rs` | `State` 新增 `detail_view: u16`（真实滚动视口高度）；`draw_detail` 在 `shell.paint` 后用 `painted.max_scroll` 回填 `cron.detail_max`、用 `painted.body.height` 回填 `cron.detail_view`；空区域/空列表/未选中三个分支把两者复位为 0；`key()` 的 `scroll_key` 改用 `st.detail_view` 代替 `st.detail.height`。新增测试与两个测试辅助函数。 |
| `src/client/tui/input.rs` | cron 焦点下把 `PageUp/PageDown/Home/End` 显式路由到 `cron::key`（该臂置于通用空臂之前）；非 cron 的 `PageUp/PageDown/Esc` 仍落空臂、走原 `scroll_page` 路径，行为不变。 |
| `src/client/tui/tasks.rs` | `scroll_page` 的 cron 分支改为委托 `cron::key(PageUp/PageDown)`，与 Home/End 共用同一套夹取与步长，避免两套口径；Notes/Tasks 分支不变。新增测试。 |

选中项切换时详情回顶部的现有行为保留：`tasks::move_selection`（cron 焦点）→ `select_cron` 仍把
`cron.detail_scroll = 0`；`cron::move_selection`、`cron::open`、`select_cron` 的复位逻辑均未改。

## 三、新增测试及覆盖说明

| 测试名称 | 位置 | 覆盖行为 |
|---|---|---|
| `detail_scroll_clamps_to_painted_content` | `src/client/tui/cron.rs`（`client::tui::cron::tests`） | 「cron 详情滚动范围按实际内容夹取」：用 `TestBackend` 真实绘制 60 行目标的 cron 详情。小视口（40×12）下断言 `detail_max > 0`、`detail_view` 取自绘制（`0 < view < 12`），`End` 直达 `detail_max`，到底后再 `PageDown` 仍停在 `detail_max`（不越界）；同一内容换大视口（40×200）放得下时 `detail_max == 0`，`End/PageDown` 都停在 0。改前 `detail_max` 恒 0，`max > 0` 与 `End == max` 断言会失败。 |
| `cron_scroll_events_move_detail_not_selection` | `src/client/tui/tasks.rs`（`client::tui::tasks::tests`） | 「滚动事件在 cron 焦点下作用于详情而非列表选择」：真实绘制使 `detail_max > 0` 后，`scroll_page(PageDown)` 与 `wheel(ScrollDown)` 都使 `cron.detail_scroll > 0` 且 `cron.selected` 不变；随后 `move_selection(1)`（上下键）仍切换选中项并把 `detail_scroll` 复位为 0。改前 `detail_max` 恒 0，翻页/滚轮后 `detail_scroll > 0` 断言会失败。 |

## 四、测试命令与结果摘录

### 4.1 全量（验收要求命令）

命令（在本卡 worktree 内运行）：

```
cargo test --locked -p rumi
```

退出码：`0`

结果原文摘录：

```
     Running unittests src/lib.rs (.../debug/deps/rumi-3d6dc183a4adb0c6)

running 709 tests
...
test client::tui::cron::tests::detail_scroll_clamps_to_painted_content ... ok
...
test client::tui::tasks::tests::cron_scroll_events_move_detail_not_selection ... ok
...
test result: ok. 705 passed; 0 failed; 4 ignored; 0 measured; 0 filtered out; finished in 3.11s

     Running unittests src/main.rs (.../debug/deps/rumi-f1c622b95a84053e)

running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

计数：lib **705 passed; 0 failed; 4 ignored**（共 709）；main 0 passed; 0 failed。

### 4.2 新增测试定向运行

命令：

```
cargo test --locked -p rumi -- client::tui::cron::tests::detail_scroll_clamps_to_painted_content client::tui::tasks::tests::cron_scroll_events_move_detail_not_selection
```

退出码：`0`；结果原文：

```
running 2 tests
test client::tui::tasks::tests::cron_scroll_events_move_detail_not_selection ... ok
test client::tui::cron::tests::detail_scroll_clamps_to_painted_content ... ok

test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 707 filtered out; finished in 0.01s
```

### 4.3 CI 对齐检查

命令：`cargo check --locked --all-targets`；退出码：`0`（`Finished dev profile ... in 10.31s`）。

## 五、合入结果

**land 成功。** 代码修复提交在本卡 worktree 内用 `rumi worktree land` rebase 到 origin/main 并推远端，输出原文：

```
task/1a281faa5e2-2d 已落地 origin/main：ba966f17，1 个提交
```

落地后 origin/main 上能读到本改动的核对（`git fetch origin --prune` 后）：

- `git rev-parse --short origin/main` → `ba966f17`；`git log --oneline -1 origin/main` →
  `ba966f17 fix(tui): cron 详情页可滚动，滚动上限取自实际绘制`。
- `git show origin/main:src/client/tui/cron.rs` 含新增 `pub(super) detail_view: u16`、
  `ui.tasks.cron.detail_max = painted.max_scroll;`、`ui.tasks.cron.detail_view = painted.body.height;`
  及 `scroll_key(..., st.detail_view, code)`，证明改动已在 origin/main。
- `git rev-list --count origin/main..HEAD` → `0`（worktree 与 origin/main 一致）。

本报告文件随后单独提交并再次 `rumi worktree land` 落地（见报告提交）；代码修复提交 `ba966f17`
始终是 origin/main 的祖先，上述核对持续成立。