# TUI 响应式布局适配报告

任务卡：1a2822b7847-1d6。基线：origin/main（含 1a281faa5e2-2d 落地的 ba966f17/3845cd8e，cron 详情滚动修复未回退）。

## 一、断点档位定义

档位只按**运行时终端宽度**自动判定（`tasks.rs` 的 `breakpoint(width)`），没有开关、配置项、环境变量或启动参数。宽度取自每帧 `frame.area()` 派生的页面区，resize 事件沿用现有管线（`spawn_keys` 转发 `Event::Resize` → 主循环 `dirty` → 重绘）实时重排，无需重启。

| 档位 | 宽度 | 布局 |
|---|---|---|
| Compact（窄屏手机档） | < 80 列 | 上下堆叠 / 单栏退化（见下） |
| Regular（常规档） | 80–159 列 | 既有左右分栏，不变 |
| Wide（宽屏档） | ≥ 160 列 | 既有左右分栏，不变（回归基线） |

高度不参与档位判定，只在 Compact 档内决定堆叠是否放得下两个可用面板（`compact_stack`：上段按百分比取高并夹在上下限，下段保底行数；放不下返回 None，调用方退化为单栏）。Regular 与 Wide 当前共用既有分栏逻辑——80 列以上既有 `list_column_width` / `DETAIL_MIN_COLS` 夹取已能工作，本次不改其行为；档位边界为后续差异化留口。

### Compact 档各面板取舍

- **Split（默认）**：左列表右详情 → **列表在上、详情在下**，各占全宽。列表高度 = 内容高 × 40%，夹在 6–14 行（高终端把多余行让给详情阅读）；详情保底 8 行（含详情列顶部固定 1 行留白，兼作分隔）。内容高 < 14 行时退化为**单栏列表**，右键仍按原 PaneMode 循环切到 DetailOnly 全宽看详情（键位语义不变）。列表内 Notes/Tasks/Cron 三段沿用既有 `split_left_sections` 纵向分配与压缩。
- **DetailChat（Tasks/Cron/Notes 三焦点一致）**：左详情右对话 → **详情在上、对话在下**，各占全宽，各 50% 起算；详情保底 8 行、对话保底 8 行（对话含 composer）。放不下对话时只画详情，与宽屏放不下两栏时的退化口径一致。Notes 的通栏底栏输入框、对话正文留白口径不变。
- **DetailOnly / ListOnly**：本就是单栏，不变；`fullscreen_detail_column` 在 <48 列已用全宽，48–79 列居中留白口径维持原样。
- **滚动与换行**：详情/列表/转录各自独立滚动，全部沿用 `detail.rs` `Shell::paint` 的 `painted.max_scroll` / `painted.body.height` 回填口径（cron 的 `detail_max`/`detail_view` 同源），未另造一套；长文本由既有 `wrap_spans_hanging` / `transcript::layout` 按可用宽度折行，滚到底可读到正文末尾。列表偏移夹在 `list_max` 内。

## 二、改动文件清单

代码改动只有一个文件（未动 `src/client/tui/` 以外任何代码，无需扩面理由）：

| 文件 | 改动 |
|---|---|
| `src/client/tui/tasks.rs` | +301/−1：新增 `Breakpoint` 档位与 `breakpoint()`、`compact_stack()` 及 Compact 常量；`layout_task_columns` 在 Compact 档改走上下堆叠（Split 与 DetailChat 两处），Regular/Wide 路径原样保留；新增 11 个测试 |

交付产物（本 worktree 内）：

- `reports/tui-responsive-layout.md`（本报告）
- `reports/tui-responsive-layout-tests.log`（落地后 HEAD 全量测试日志：732 passed / 0 failed / 4 ignored）

## 三、各断点档位对应的自动化测试

均在 `src/client/tui/tasks.rs` tests 模块，`cargo test --locked --lib client::tui::tasks::` 可复跑。

**档位判定**
- `breakpoint_tiers_follow_terminal_width`：40/79→Compact，80/159→Regular，160/400→Wide 的边界。

**Compact 档**
- `compact_split_stacks_list_above_detail`：50×24 下 Split 列表在上详情在下、各占全宽、保底行数。
- `compact_split_caps_list_height_on_tall_terminals`：44×60 高终端列表封顶 14 行，多余行让给详情。
- `compact_split_falls_back_to_list_only_when_too_short`：50×10 高度不足退化单栏列表。
- `compact_detail_chat_stacks_detail_above_chat_for_all_focuses`：Tasks/Cron/Notes 三焦点 DetailChat 均上下堆叠、保底行数。
- `compact_detail_chat_hides_chat_when_too_short`：50×12 放不下对话时只画详情。
- `compact_detail_chat_renders_without_panic`：44×30 全帧渲染冒烟（Cron/Notes 两条绘制路径），详情只占上半段。
- `compact_detail_and_list_scroll_clamp_to_real_content`：44 列长文折行、`detail_scroll` 夹取到回填的 `detail_max`、滚到底可读末尾、列表偏移夹在 `list_max`。
- `compact_cron_detail_scroll_backfill_survives`：44 列 cron 详情 `detail_max`/`detail_view` 仍按实际绘制回填（不回退 ba966f17 修复）。

**Regular / Wide 档（回归）**
- `regular_and_wide_split_keep_side_by_side`：80/120/160/240 列 Split 仍是左右分栏，列表宽等于既有 `list_column_width`。
- 既有宽屏测试全部原样通过，未改一行：`detail_chat_outer_layout_uses_fullwidth_before_split`（260 列）、`notes_detail_chat_uses_full_width_at_207_columns`、`notes_detail_chat_under_200_keeps_hard_min_with_clipping`（180 列）、`detail_chat_composer_matches_current_at_207_by_50`、`fullscreen_detail_column_keeps_centered_reading_width`（60 列居中口径不变）等。

**resize**
- `resize_relayouts_panes_without_restart`：同一 Terminal 120→44→120 列，命中区随帧从左右分栏切到上下堆叠再切回，不重启。

## 四、合入结果

**land 成功。** `rumi worktree land` 输出：`task/1a2822b7847-1d6 已落地 origin/main：261ffc6e，1 个提交`（首次推送因 origin/main 已前进被拒，fetch 后重跑成功）。

落地后 origin/main 可读到本改动：`git show origin/main:src/client/tui/tasks.rs` 含 `Breakpoint::Compact` / `compact_stack`（4 处匹配）；`git merge-base --is-ancestor HEAD origin/main` 成立，origin/main  tip 即 `261ffc6e feat(tui): 响应式断点布局——窄屏(<80列)自动上下堆叠，宽屏保持不变`。

验证（落地后 HEAD）：`cargo check --locked --all-targets` 通过；`cargo test --locked --workspace` 732 passed / 0 failed / 4 ignored（日志见 `reports/tui-responsive-layout-tests.log`）；`cargo test --locked --lib client::tui::` 176 passed / 0 failed。

已知无关抖动：`agent::rig_loop::tests::streaming_reasoning_reaches_the_session_before_the_final_answer` 在全量并行下偶发失败（多次全量中观察到 2 次），单独跑与模块内跑稳定通过；该模块本次零改动（diff 仅 `src/client/tui/tasks.rs`，agent 不依赖 TUI），属既有时序敏感抖动，与本改动无关。

## 五、未改动项

- **线协议**：`crates/rumi-core` 零改动，未新增/修改任何 `ClientMsg`/`ServerMsg`。
- **hub 侧**：`src/hub/`、调度、任务卡语义零改动；本改动纯客户端渲染与布局。
- **键位语义**：上下键切换选中、PageUp/PageDown/Home/End 滚动详情、左右键 PaneMode 循环（Split↔ListOnly↔DetailOnly↔DetailChat）、Esc 退出路径全部不变；Compact 档只改矩形分配，不改任何按键处理。
- **配置面**：未新增配置项、环境变量或启动参数；档位纯由运行时终端尺寸判定。
- **既有修复**：ba966f17/3845cd8e 的 cron 详情滚动回填未回退，并有窄屏回归测试覆盖。