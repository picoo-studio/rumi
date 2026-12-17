# 09 · TUI 客户端

本册覆盖 `src/client/tui/` 全部 36 个文件：主循环与输入、聊天转录、任务/笔记/琢磨/cron 面板、终端链接、绘制管线、命令分发与重连。TUI 只渲染与发命令，本地不做任务状态机。
本条目覆盖 TUI「Mulling 页」（原 Tasks 页）的核心实现 `src/client/tui/tasks.rs`。该页左栏按 Notes / Tasks / Cron 三段排布，右侧共用详情列，支持 ListOnly / Split / DetailOnly / DetailChat 四种栏模式；任务数据全部由 Hub 推送，本地只维护选中、筛选、草稿与渲染缓存等纯 UI 状态。所有任务操作（暂停/删除/改派/回答/撤回）都封装成 `ClientMsg` 发往 Hub，列表变化以 Hub 回推的快照为准，本地不做任务状态机。文件尾部带 22 个单元测试，覆盖详情按需拉取、删除二次确认、分栏宽度阈值与 Notes 栏模式切换等行为。

> **本次改动（task 1a283a1d9d7-4f9）**：`StepStatus::NoChange` 在任务页与详情行视同已了结步骤参与分组/筛选，渲染标记「≠」（control.rs）/摘要「 · 无需改动」（step_summary.rs），与 Skipped 同列；本册其余行号为旧评审基线快照，尚待另行对账。

### `src/client/tui/tasks.rs`（4920 行）

- 读取深度：全文读取（1–4920 行，分页读完）。注：view 工具单次输出在约 20KB 处截断，实际按约 500 行/页分页（1–599、590–1100、1101–1713、1700–2200、2195–2692、2688–3200、3150–3650、3645–4150、4145–4650、4630–4920，段间有重叠），已读到 EOF，无未读段。
- 职责：实现 Mulling 页的任务/笔记/定时三段列表与共用详情的渲染、导航与点击命中；把用户的任务操作（控制、改派、确认回答、撤回、删除、追问）转成协议消息发给 Hub，并消化 Hub 回推的快照与回执做本地 UI 回写。详情渲染带布局缓存与增量追加优化；事件面板直接读本机账本，不走协议。

#### 关键类型/函数/常量（按功能块）

**状态与数据同步（Hub → 本地）**
- `State`（L24）：整页 UI 状态——`records`（Hub 快照）、`bookings`（Cron 预约只读行）、`deleted`（最近删除档）、`details`/`detail_requests`（按需详情及按 `updated_ms` 去重）、`answers`（回答草稿表）、`detail_cache` 及命中/全量/增量计数、`events`（本机事件面板）、三段焦点与栏模式等。
- `State::sync`（L320）：吃 `ServerMsg::Tasks` 快照；问题版本变更时清草稿、已回答回填草稿、选中卡消失时清选中。
- `State::sync_crons`（L442）/ `refresh_bookings`（L447）：定时项同步并生成预约行。
- `State::set_deleted`（L464）：接 `ServerMsg::DeletedTasks`。
- `State::selected_task`（L388）/ `selected_detail`（L406）/ `apply_detail`（L410）/ `request_detail`（L416）：已结束卡快照只带摘要，选中时发 `ClientMsg::TaskDetail` 补全量，按版本只发一次；更新的快照不会被旧详情顶替。
- `State::shown`（L452）/ `task_order`（L478）：任务+预约合并排序；running 组按 priority 降序，其余按 `queue_order`。

**筛选与列表行**
- `Page`（L140，Current/Tasks）、`ListFocus`（L147，Tasks/Cron/Notes）、`PaneMode`（L155，ListOnly/Split/DetailOnly/DetailChat）、`ListRow`（L247，Header/Blank/Task）。
- `pending_filters`（L255）/ `matches_pending`（L271）/ `list_rows`（L280）：活跃恒显示，已结束/最近删除有内容才出标签；分组交给 `task_view::list_rows`。
- `set_pending_filter`（L4030）：切到「最近删除」档才发 `ClientMsg::DeletedTasks`（L4042）。
- `draw_filter_row`（L1191）/ `tab_start`（L1157）：分类标签行，两侧 `<` `>` 翻页，Tasks/Notes 共用。
- 常量：`RECENTLY_DELETED = "最近删除"`（L236）、`FILTER_LABEL_COLS: u16 = 6`（L915）。

**布局（分栏与三段高度）**
- `layout`（L928）：页头 Current/Mulling 标签 + 版本号；Tasks 页走 `draw_tasks`，Current 页叠加设备运行行。
- `draw_tasks`（L2111，约 1090 行，本文件最大函数）：三段列表、任务行（状态字符、后台/阻塞/排队号/执行者/缺执行者/外链后缀）、详情列、追问底栏、点击命中登记全在此。
- `layout_task_columns`（L2038）/ `split_detail_chat_columns`（L2011）/ `split_notes_detail_chat_columns`（L2074）/ `fullscreen_detail_column`（L3251，全屏详情居中、阅读宽上限 132 列）/ `list_column_width`（L1990）/ `section_heights`（L1884）/ `split_left_sections`（L1921）/ `draw_section_chrome`（L1942）/ `draw_dividers`（L1971）。
- 常量（均实测）：`LIST_PERCENT: u16 = 38`（L230）、`LIST_MIN_COLS = 24`（L231）、`LIST_MAX_COLS = 56`（L232）、`PANE_GAP = 3`（L234）、`DETAIL_MIN_COLS = 36`（L238）、`CHAT_PERCENT = 36`（L240）、`CHAT_MIN_COLS = 80`（L241）、`DETAIL_CHAT_MIN_COLS = 120`（L242）、`NOTES_DETAIL_CHAT_DETAIL_MIN_COLS = 120`（L243）、`NOTES_DETAIL_CHAT_CHAT_MIN_COLS = 80`（L244）、`SECTION_MIN = 6`（L1603）、`EMPTY_SECTION = 2`（L1604）、`SECTION_DIVIDER = 1`（L1605）。

**详情渲染与缓存**
- `DetailLayoutKey`（L169）/ `DetailLayoutCache`（L191）：以任务 id、宽高、调色板、展开态、草稿态等为键缓存折行结果；`can_incremental_append_additions`（L720）允许「新增要求」纯追加时增量补行（计数器 `detail_cache_hits/full_builds/incremental_appends`）。
- `sanitize_detail_title`（L632）、`row_style`（L678）/ `glyph_style`（L689）/ `finished`（L663）、`addition_style`（L776）/ `render_addition_lines`（L782）、`inline_link_hits`（L3200）、`styled_step_prefix`（L3238）、`is_thinking_step`（L3234）。
- `THINKING_PREVIEW_ROWS: usize = 2`（L2722，函数内常量）：已结束推理步默认折叠 2 行，运行中全文展开；`toggle_thinking`（L3841）切换。
- `toggle_goal`（L3772）；`EventsPane`（L163）+ `toggle_events`（L3785）/ `toggle_events_at`（L3792）/ `task_events`（L3822，读本机 `ledger::task::projected` + `archived_events` 拼回压缩前事件流，不经协议）/ `events_open`（L3834）。
- `alt_hints_key`（L3855）/ `detail_alt_full`（L3886）：底栏「更多操作」按住 Alt 展开，终端上报不了单独 Alt 时 `alt+h` 钉住。
- `task_live_status`（L1043）：从聊天气泡取运行中 job 的实时状态；`background_lane`（L1036）：source 为 cron/agent/send/api/audit 标「后台」。

**操作命令（本地 → Hub）**
- `send_control`（L3642）：统一发 `ClientMsg::TaskControl { id, action, .. }`（L3651），toast 报「已发送…请求」。
- `toggle_key`（L3666，空格暂停/继续，动作合法性由 `task_view::toggle_action` 判定）；`delete_key`（L3677，d 两次确认 + `ledger::control::check`，列表等 Hub 回推）。
- 改派：`ReassignForm`（L120）、`reassign_candidates`（L1298）、`begin_reassign`（L1325，运行中须先停止）、`reassign_key`（L1360）、`submit_reassign`（L1387，发 `ClientMsg::TaskReassign`，L1396）、`draw_reassign`（L1533）。
- `begin_compose`（L1272）：带 `@runner` 草稿跳回 Current 页；`enter_key`（L3703）：定时来源任务跳定时段；`open_task`（L3757）：反向从定时详情跳任务；`open_external_in_terminal_key`（L3720）/ `open_external_reference`（L3739，只放行外部 URL 和 `llm --resume`/`rumi task show` 白名单命令）。
- 执行者标注：`device_dimension_enabled`（L1072）/ `task_execution_name_device`（L1094）/ `task_execution_label`（L1149）；`assignee_is_missing`（L1286，对照 `ledger::task::MISSING_ASSIGNEE` 与 `executor::is_archived_name`）。

**验收/确认回答交互**
- `AnswerDraft`（L127）：choice/text/cursor/submission/sent_ms/accepted/error；`ANSWER_WAIT_MS: u64 = 15_000`（L137）：回执等待窗口，超时保留草稿可重试同一 `submission_id`。
- `answer_key`（L3266）/ `focus_answer`（L3282）/ `choose_answer`（L3296）：仅原提出人（`ledger::control::same_requester_identity`）可答。
- `submit_answer`（L3318）/ `submit_confirmed_answer`（L3322，危险选项 Enter 确认后走这里）/ `submit_answer_inner`（L3351）：校验 blocked 状态、问题版本、文本 ≤ 16000 字节（L3388），发 `ClientMsg::TaskAnswer`（L3417）。
- `withdraw_key`（L3436，u 键发 `ClientMsg::TaskAnswerWithdraw`，L3475）/ `withdraw_receipt`（L559）。
- `answer_receipt`（L585）：按 `submission_id` 匹配回执，权威成功后旧失败回执不能撤销。
- `answer_paste`（L3486，粘贴同样限 16000 字节，L3508）/ `answer_copy_text`（L3523）/ `answer_key_event`（L3543，独立键盘焦点：i 进入、Tab/方向循环、Enter 选项→提交、自由输入行编辑）。
- `draw_answer_modal`（L1410）：居中弹窗，选项 ●/○、输入行、提交态文案；`submit_phase`（L703）编码草稿阶段供缓存键。
- 词条链接作答：`begin_term_answer`（L505）/ `mark_term_answer_sent`（L547）/ `clear_term_answer_submission`（L574）。

**导航、鼠标与链接**
- `Action`（L203）：全部可点动作枚举（筛选、选中、作答、改派、跳转、外链、`DictLink`、`NoteAnswer`、`CronToggle` 等），`hits: Vec<(Rect, Action)>` 登记命中区。
- `click`（L4080）/ `wheel`（L4189，滚轮 3 行步进；筛选条上滚动切档）/ `move_selection`（L4257，段内循环、边界跨段 Notes→Tasks→Cron）/ `next_focus`（L4349）/ `enter_focus`（L4366）/ `ensure_task_visible`（L4400）/ `scroll_page`（L4429）。
- 栏模式：`horizontal_pane_key`（L848）/ `cycle_pane_key`（L882）/ `set_page`（L830）/ `toggle`（L893）/ `toggle_back`（L904）/ `leave_notes_chat`（L1644）；Notes 段两态幂等（←DetailChat、→Split），谓词 `task_focused/cron_focused/note_focused/notes_chat_mode/notes_detail_chat/detail_chat_input_active`（L1607–1642）。
- 跳转与笔记联动：`select_task_row`（L1811）/ `select_note`（L1656）/ `select_cron`（L1684）/ `reconcile_mulling`（L1834，选中/焦点失效时回落）；`follow_dict_link`（L1696，URL→浏览器、Task/Note→选中、ExecutorActionConfirm→发 `ClientMsg::ExecutorActionConfirm`，L1718）/ `follow_note_or_task`（L1734）/ `matches_link_target`（L1766）/ `remember_note_link`（有所连 Hub 时发 `ClientMsg::TaskLink` 路由到 Hub 账本——跨机时卡不在本进程本地盘，本地写会落空；离线无连接才回落 `link_note_to_task` 本地写；成功后本地即时挂链接并发 `net_apply::tasks_request` 刷新）/ `note_chat_sent`。
- Notes 筛选/搜索：`set_note_filter`（L3894）/ `set_note_group`（L3908）/ `notes_group_key`（L3919，g/G）/ `notes_filter_key`（L3942，f/F）/ `notes_search_key`（L3958，`/` 即时搜索）。
- 外链：`screen_links`（L82）/ `mark_external_spans`（L96）/ `external_link_style`（L78）。
- 空态：`empty_hint`（L1173）/ `empty_detail`（L1182）：区分「没数据」与「没连上 hub」。

**测试（L4463–4920，22 个 `#[test]`）**
- 详情按需：`detail_request_fills_in_what_the_slim_snapshot_dropped`（L4510）、`detail_is_requested_once_per_version`（L4539）；删除等 Hub：`delete_waits_for_the_hubs_task_list`（L4619）；回答复制（L4477）；标题折行与元数据相邻（L4569）；新增要求加粗样式（L4643）；全屏阅读宽（L4673）；DetailChat/Notes 分栏阈值与降级（L4683–4830）；Notes 栏模式幂等与残留态归位（L4832–4919）。

#### 上下游

- 依赖：`rumi_core::protocol`（`ClientMsg`、`Task/TaskAction/TaskStep/TaskAnswer/TaskConfirmation`、`Scope/Phase/StepStatus`、`RUMI`、`device_agent_target/parts`、`now_ms/nid`）；`crate::presentation::links`（`DictLink/LinkKind`）；`crate::ledger`（`task::MISSING_ASSIGNEE/projected/archived_events`、`control::check/verb/same_requester_identity`、`context::label`、`format_ts`、`step_summary`）；`crate::executor::is_archived_name`；`crate::data_dir_or_default()`。TUI 兄弟模块：`task_view`（状态分组/详情行模型）、`notes`、`cron`、`task_followup`（追问底栏草稿/重启）、`detail`（Shell/footer）、`paint`、`markdown`、`term_links`、`frame`（DetailChat 聊天列）、`activity`（设备/池状态）、`theme`、`agents`、`input`、`net_apply`。
- 被谁使用：`state.rs`（`UiState.tasks` 持有 `State`）；`frame.rs` 调 `layout` 渲染整页；`input.rs`/`commands.rs` 分发按键到 `toggle_key/delete_key/answer_key_event/reassign_key/move_selection` 等；`mod.rs` 主循环调 `request_detail`（L296）；`net_apply.rs` 把 `ServerMsg::Tasks/TasksPacked/DeletedTasks/TaskDetail/Crons/TaskAnswerReceipt/TaskAnswerWithdrawReceipt` 回放进 `sync/set_deleted/apply_detail/sync_crons/answer_receipt/withdraw_receipt`；`notes.rs/cron.rs/task_view.rs/term_links.rs/task_followup.rs/status.rs/activity.rs/progress.rs` 互调选中、跳转与谓词。

## 本组要点 · 09a（供主文档）

- **任务面板是纯投影，不做状态机。** 任务列表、状态、排队号全部来自 Hub 推送（`ServerMsg::Tasks`/`TasksPacked` 压缩包），本地 `State` 只存选中、筛选、栏模式、草稿与渲染缓存；删除/暂停等操作发出后不本地改状态，等 Hub 回推快照（有测试 `delete_waits_for_the_hubs_task_list` 钉住此口径）。操作合法性只做前置提示（`ledger::control::check`、`task_view::toggle_action`），权威判定在 Hub。
- **出站 ClientMsg**：`TaskControl`（暂停/继续/删除等，L3651）、`TaskReassign`（L1396）、`TaskLink`（笔记关联挂 kind=note 链接，路由到所连 Hub）、`TaskAnswer`（L3417）、`TaskAnswerWithdraw`（L3475）、`TaskDetail`（按需补已结束卡全量，L435）、`DeletedTasks`（翻到「最近删除」档才拉，L4042）、`ExecutorActionConfirm`（笔记词条确认，L1718）、`Tasks`/`TasksPacked`（经 `net_apply::tasks_request` 主动刷新，L1791）。
- **入站 ServerMsg**（经 `net_apply.rs` 回放）：`Tasks`/`TasksPacked` → `sync`；`DeletedTasks` → `set_deleted`；`TaskDetail` → `apply_detail`；`Crons` → `sync_crons`；`TaskAnswerReceipt` → `answer_receipt`（按 `submission_id` 幂等，成功回执不可被旧失败撤销）；`TaskAnswerWithdrawReceipt` → `withdraw_receipt`。
- **回执等待是 UI 语义不是协议状态**：回答草稿 15 秒（`ANSWER_WAIT_MS`）内显示「提交中」，超时保留同一 `submission_id` 供重试；「已提交」明确标注不代表任务完成——执行结束与任务结案分离的口径在 UI 文案层落地。
- **两个例外走本地**：事件只读面板直接读本机账本（`ledger::task::projected` + 侧车归档拼回），注释明确「不进协议也不进 rumi_task」；笔记读本地盘；笔记↔任务关联有所连 Hub 时发 `TaskLink` 路由到 Hub 账本（跨机卡不在本地盘），离线无连接才回落本地写，随后发任务快照请求同步。断线空态文案区分「没数据」与「没连上 hub」。

---

本组深读 `src/client/tui/` 下三个渲染/交互模块：`transcript.rs` 把气泡布局成可滚动、可点击的对话转录；`term_links.rs` 把任务待决问题（confirmation）做成终端词条、说明抽屉与二次确认作答；`notes.rs` 提供笔记列表与只读详情，并把正文词条、待决选项、相关任务登记成可点命中。三者都只消费 `UiState` 快照做呈现与命中登记，真正的执行/作答/写盘统一走 Hub 的 `ClientMsg` 或 `task_ops`，不在 TUI 里另造状态机。行号与常量数值均按当前 worktree 实测（`wc -l`：2933 / 2135 / 1728）。

### `src/client/tui/transcript.rs`（2933 行）

- **读取深度：全文读取（1–2933 行，分页读完）**。实际分页：1–618 / 619–1211 / 1212–1827 / 1828–2414 / 2415–2933，无未读段。
- **职责**：把 `UiState.bubbles` 布局成一屏对话转录——区分气泡（人/LLM 原话）、单行系统记录、按卡折叠的通知、待确认记录；用「段级缓存 + 行高前缀和 + 二分视口」避免每帧重排长历史；同时产出五类可点热区（@名字、↩引用、⚠报错转交、正文词条链接、通知展开）。
- **关键类型/函数/常量**（按功能块分组，函数标大致行号）：
  - **布局骨架与视口**：`Transcript`（47，`total` + `Vec<BlockRef>`）、`BlockRef`（53，段首全局行号 `start` + `Arc<Block>`）、`Block`（67，一段的行与五类热区）、`Window`（78，裁好的视口行 + 全局行号热区）、`Transcript::window`（90，`partition_point` 二分定位、只克隆视口内行段）。
  - **段缓存**：`Cache`/`CacheInner`（172/176，`RefCell` 包 map+LRU 序+行数预算+命中计数）、`Cache::body`/`hit`（200 起）、`Builder`（244，`push`/`put`/`blank`/`finish`）、`global_key`（300，调色板/名字/在线名单/词条库/已知卡集/链接开关混入签名）、`signature`（320）、`kind_tag`（312）。常量 **`CACHE_LIMIT = 8192`（41 行）**、**`CACHE_LINES = 100_000`（43 行）**（段数 + 行数双预算淘汰）。
  - **热区标记类型**：`AskMark`（327）、`ReplyMark`（335）、`NoticeMark`（343，带稳定 `key`）、`NameMark`（351）、`LinkMark`（360，携 `DictLink`）、`NameChip`（367）。常量 **`ASK = "⚠"`（373 行）**、**`REPLY = "↩"`（374 行）**。
  - **主布局入口**：`layout`（376，过滤可见/静默/过程气泡→按任务或连发分段→通知归组→待确认补录→空态）、`turn_details_key`（532）、`push_turn_details`（538，本轮工具详情折叠）、`record_key`（591）、`bubble_key`（603，参与渲染的每个量都入签名，停止标题取自任务快照单独计入）。
  - **分段与归类判据**：`task_topic`（640）、`same_turn`（647）、`is_record`（660）、`system_action`（667）、`presence_tail`（688）。常量 **`CLUSTER = 5 * 60 * 1000`（36 行，普通连发 5 分钟一段）**、**`AGENT_SEP = " · "`（37 行）**。
  - **通知折叠**：`notice_group`（701，先卡号→job 反查→自成一条）、`notice_key`（719）、`notice_cache_key`（727）、`is_notice`（746）、`relayed`（789）、`task_result`（797）、`notice_tag`（813）、`notice_card`（822）、`notice_title`（833）、`notice_body`（839）、`strip_mention`（845）、`notice_device`（853）、`notice_mark`（863，`←/↳/<</→`）、`notice_label`（874）、`followup_notice`（884，追问不接展开）、`notice_brief`（889）、`notice_id`（909，>10 字符只留后 8 位）、`notice_row`/`notice_row_spans`（918/929）、`notice_mark_style`（943）、`notice_head_spans`（951）、`render_notice`（966，折叠一行/展开按时间追加）。
  - **系统记录**：`render_record`（1104，`✓/X/?` 前缀）、`stop_record`（1147）、`insert_at_before_live`（1153，历史插在整段执行前）。
  - **气泡渲染**：`bubble_cap`（1167，本人 `cols*2/3`）、`peer_cap`（1172，他人 `cols*8/10`）、`render_bubble`（1176，右对齐/左对齐两套、连接线拐角、尾部图标）、`speech_settled`（1486，仅 Done/Error 出正文）、`link_glyph`（1490）、`peer_lead`（1502）。局部常量 **`GAP = 2`（1329 行）**；表头钟点预留 `reserve = 8`（render_bubble 内）。
  - **尾部图标与热区登记**：`ask_button`（1520）、`TailIcon`（1532）、`tail_icons`（1539）、`icons_that_fit`（1562）、`icon_span`/`icon_width`（1579/1583）、`note_icon`（1587）、`remember`/`remember_reply`/`remember_links`/`remember_names`（1604/1616/1629/1648）、`name_chips`（1666，`名字 · assistant` 拆两个热区）。
  - **引用与报错转交**：`ask_for`（1707）、`reply_quote`（1714，`> ↩ 名字：…`）、`quote_name`（1749）、`technical_error`（1763）、`handoff_text`（1780）、`error_excerpt`（1789，自首条错误行起取 12 行、约 600 字上限）、`error_line`（1813，error/panic/traceback/npm ERR 等特征）。
  - **正文折行与词条核验**：`speaker_color`（1835）、`paint_body`（1842，仅测试）、`paint_body_with_check`（1851，折行带走链接、`↩ ` 引用行灰化）、`MissingKind`（1894）、`RefCheck`（1898，已知卡集 + 卡/笔记存在性缓存，笔记缺失只灰化不加后缀）、`annotate_missing_refs`（1977，查无此卡标红）。
  - **加载行**：`working_line`（2015）、`readable_line`（2036）、`quiet_progress`（2101，去轮次/工具英文名）、`with_zhengzai`（2147）。常量 **`READABLE_WIDTH = 48`（2031 行，约 24 个汉字）**。
  - **测试**（约 2160–2933）：夹具常量 `CARD/TITLE/TEXT/TS`（2164–2167），覆盖私信回放、`/hub` 渲染、本轮详情折叠、cron/追问/自派单折叠、执行器动作确认点击只发 confirmation_id、缺失卡/笔记标记等。
- **上下游**：依赖 `super::paint`（fit/pad_spans/push_side/span_width/wrap_spans/PROMPT）、`super::progress::TaskIndex`、`super::activity`、`super::task_view`、`super::attachments`、`super::terminal`、`super::markdown`、`super::notes::link_cells`、`super::{visible,Bubble,Kind,UiState}`；`crate::client::theme::Palette`、`crate::presentation::links::{task_id_at,DictLink,LinkKind}`、`crate::ledger::phase_name`、`crate::task_ops`/`crate::data_dir`、`crate::agent::llm::one_line`、`rumi_core::protocol`。被 `frame.rs`（`transcript::layout`，158 行）驱动；缓存挂 `UiState.transcript_cache`（state.rs 153），展开态 `UiState.notice_open`（141）、行内链接开关 `UiState.note_links`（148）；热区经 frame/input 换算成屏幕命中。

### `src/client/tui/term_links.rs`（2135 行）

- **读取深度：全文读取（1–2135 行，分页读完）**。实际分页：1–679 / 680–1323 / 1324–1945 / 1946–2135，无未读段。
- **职责**：待决问题的「终端词条」层——从任务快照同步选项/说明/异常卡片，渲染 OSC8 可点词条与命中区，管理说明抽屉（最多 2 层）、待决清单、定位视图；选项作答走 5 秒二次确认后经 `ClientMsg::TaskAnswer` 发往 Hub；另负责外部 URL/注册协议/新终端命令的安全打开。
- **关键类型/函数/常量**（按功能块分组）：
  - **常量**：**`FULLWIDTH_OPEN = '（'`（22 行）**、**`FULLWIDTH_CLOSE = '）'`（23 行）**、**`OPTION_SEP = "　"`（24 行，全角空格）**、**`DRAWER_DEPTH = 2`（25 行）**、**`ACTIVE_QUESTIONS = 2`（26 行，前 2 个可答、其余排队）**、**`CONFIRM_WAIT = Duration::from_secs(5)`（27 行）**。
  - **外部打开**：`ExternalLinkOps`/`EXTERNAL_LINK_OPS`（30/34，注入点便于测试）、`is_external_url`（38，http/https/ws/wss）、`open_in_browser`（47）、`open_registered_link`（58，拦截 http/https/rumi-note/rumi-task/javascript/data/file/vbscript 及带凭据/空 host）、`open_system_link`（72，拒控制字符）、`open_system_link_platform`（80 Windows ShellExecuteW / 103 macOS `open`、其余 `xdg-open`）、`open_task_external`/`_with`（119/123）、`spawn_command`（145）、`open_command_new_terminal`（159 macOS osascript / 184 Linux 候选终端 / 200 Windows cmd / 205 其他不支持）。
  - **目标与命中模型**：`Confirmation`（209，target/label/cost/deadline/detail_text）、`TermKind`（218：Option/Explain/Exception/Queued/Stale/Locate/Defer）、`TermTarget`（229，task/question/version + 可选 option/explanation id + 标题）、`TermMark`（241，transcript 坐标）、`TermHit`（250，屏幕坐标）、`TermCard`（259）、`DrawerPage`（271）、`PendingList`（282）、`State`（290，cards/queue/marks/hits/focus/drawer/list/locate/confirmation）。
  - **`State` 方法**（311 起）：`pending_count`、`focus_label`、`focusable`（排除 Stale/Queued 且位次 < ACTIVE_QUESTIONS）、`pending_position`、`pending_cards`、`clear_frame_marks`。
  - **同步与 URI**：`is_term_question`（369）、`osc8_uri`（379，`rumi://term/v1/{kind}?task=&question=&version=…`）、`enc`（403，百分号编码）、`sync`（417，新问题入列、已答/换版置灰）。
  - **确认态**：`banner_line`（491）、`confirmation_label`（501）、`confirmation_wait`（511）、`confirmation_pending`（519）、`expire_confirmation`（523，超时或目标失效即撤销）、`confirm_option`（540）、`confirmation_key`（584，Enter 提交 / Esc 取消）。
  - **卡片渲染**：`append_cards`（629）、`paint_card`（675，标题行 + 选项 + 依据/风险）、`option_style`（782）、`explain_style`（796）、`remember`（809）、`wrap_terms`（822，逐字折行并登记热区）、`push_part`（875）。
  - **视口与命中**：`reveal_focus`（900）、`publish_hits`（930，transcript→屏幕坐标）、`hit_at`（950）、`screen_links`（957，供 OSC8 下发，附 `&source=`）。
  - **打开与激活**：`open_uri`（1009）、`handle_external_request`（1021）、`open_uri_checked`（1032，校验 source/版本/引用）、`click`（1094）、`activate`（1130）、`validate_target`（1141，仅原提出人、blocked、未答、版本一致）、`check_queue`（1170）、`activate_checked`（1187，Locate/Defer/Explain/Exception/Option 分派）、`submit_option`（1290，`begin_term_answer`→`ClientMsg::TaskAnswer`，失败回滚）。
  - **抽屉与清单**：`open_drawer`（1357）、`push_drawer`（1401，超 2 层提示）、`activate_reference`（1410，Explanation/File/Command/Message 只查看不执行）、`close_drawer_layer`（1474）、`drawer_open`（1492）、`open_pending`（1498）、`list_target`/`list_targets`（1519/1536）、`pending_list_key`（1551）、`draw_pending_list`（1611）、`draw_drawer`（1787，底部约 1/3 屏、`.max(6)`）。
  - **键盘总入口**：`key`（1967，确认态→清单→抽屉→定位→词条焦点导航；`g` 开待决）、`cycle_focus`（2119）。
- **上下游**：依赖 `super::paint`、`super::tasks`（submit_confirmed_answer/screen_links/open_task/begin_term_answer 等）、`super::status`（pending_tasks/shortcuts）、`super::UiState`；`crate::client::term_uri::{LinkKind,TermUri}`、`rumi_core::protocol::{ClientMsg,TaskExplanation,TaskExplanationKind,TaskQuestion,TaskReferenceTarget}`、`crossterm::event`、`tokio::sync::mpsc`、`url::Url`、`windows_sys`（Windows）。被 `frame.rs`（`draw_drawer`，58 行）、`terminal.rs`（`screen_links`，170 行）、`input.rs`（`click`/`key`）、`tasks.rs`（`sync`，3352 行）调用；状态挂 `UiState.term_links`（state.rs 150）。

### `src/client/tui/notes.rs`（1728 行）

- **读取深度：全文读取（1–1728 行，分页读完）**。实际分页：1–597 / 598–1146 / 1147–1683 / 1684–1728，无未读段。
- **职责**：Mulling/Tasks 页的笔记段——列表（日期分类 + 二级域词 + 全文搜索）与只读详情渲染；按秒节流扫目录、异步读正文并缓存；登记笔记↔任务外链；把正文词条、待决选项（AVG 式）、相关任务换算成可点命中。笔记内容本身只读，写入/作答走 Hub 或 `task_ops`。
- **关键类型/函数/常量**（按功能块分组）：
  - **数据模型**：`Entry`（21，name/bytes/mtime/priority）、`Filter`（31：Active/Previous/Resources/Archive）、`Filter::label`（39，活跃/以前/规则/归档）、`State`（51，entries/selected/filter/group/query/searching/offset/list/total/bodies/remote/请求与内容缓存）。
  - **`State` 方法**（79 起）：`update_day`、`set_remote`（换源清缓存）、`selected_entry`、`has_search_bar`、`searching_scope`、`truncated`、`header_rows`（与 tasks.rs 左栏高度共用）、`visible`（搜索时忽略分类/域词全目录搜）、`ensure_bodies`/`ensure_bodies_in`/`ensure_bodies_remote`（按 mtime 增量建正文索引）、`matches_query`、`groups`（出现≥2 次的域词才立标签）、`prune_group`、`set_group`、`visible_entries`/`visible_len`、`tabs`、`set_filter`、`set_query`、`clear_search`、`reveal`（链接跳转不被分类/搜索挡住）、`replace_entries`、`reconcile_selected`。
  - **分类与搜索判据**：`same_note`（420，按 stem 比）、`group_key`（428，去前缀后的域词）、`group_matches`（447）、`note_group`（451，R-→规则、Archive-→归档、其余按本地日期今天/以前）、`search_matches`（470，忽略大小写、空格分词**任一命中**、文件名+正文）、`sort_entries`（483，复用 `note::order_notes`）。
  - **格式化**：`format_local`（492）、`format_list_time`（501）、`format_bytes`（510，字节/KB/MB）。
  - **刷新与异步加载**：常量 **`SCAN_INTERVAL = Duration::from_secs(1)`（522 行）**、`scan_due`（525）、`refresh`（532）、`apply_list`（546）、`Loaded`（562，List/Content 带请求 id）、`request_id`（570，原子自增）、`request_visible`（576，`spawn_blocking` 列目录/读正文）、`apply_loaded`（610，按请求 id 与源校验丢弃陈旧结果）、`refresh_now`（635，跳过节流）。
  - **笔记↔任务链接**：`linked_notes`（640）、`related_tasks`（647）、`note_label`（658）、`active_note`（667）、`selected_note_reference`（671）、`has_note_link`（687）、`link_note_to_task`（694，走 `task_ops::link_task` 写本地盘，仅离线无 Hub 连接时的回落路径）、`attach_note_link`（711，挂链接后本地记录同步，不等 Hub 回推）。
  - **列表绘制**：`cached_content`（726）、`draw_filters`（736）、`draw_scope_hint`（753）、`draw_truncated_hint`（768）、`draw_groups`（789）、`draw_search_bar`（816）、`draw_list`（849，头部行让位规则 + 选中滚动 + 每行登记 `Action::JumpNote` + 滚动条）。
  - **详情绘制与命中**：`draw_detail`（1019，frontmatter 链接区 + Markdown 正文 + 待决选项插行 + 相关任务，换算 `Action::DictLink/NoteAnswer/JumpTask`）、`dict_link_label`（1223）、`OptionRow`（1235）、`linked_task_ids`（1243）、`link_task_id`（1251）、`recolor_links`（1262，已登记链接换金色）、`pending_options`（1283，`indent = 2`，危险选项仍走 Enter 确认）、`link_cells`（1339，折行后各段链接列区间，供 transcript/tasks 复用）、`fit_plain`（1354）。
  - **测试**（约 1367–1728）：本地午夜分类迁移、链接打开旧笔记、换源丢弃陈旧结果、正文搜索（含真盘夹具）、OR 分词、头部行数、笔记+对话分栏留白与输入框通栏等。
- **上下游**：依赖 `super::paint`、`super::tasks::Action`、`super::detail`（Shell/empty/section_header）、`super::markdown::paint_markdown_with`、`super::term_links`（TermTarget/TermKind/option_style）、`super::task_view::pending_confirmation`、`super::UiState`；`crate::note_name::{prefix_badge,stem,PREFIX_SEP}`、`crate::presentation::links::{dict_link_from_frontmatter,DictLink,LinkKind}`、`crate::agent::tools::note`（notes_dir/read_note/read_note_for_ui/list_notes_for_ui/order_notes/note_links/NoteEntry）、`crate::ledger::{local_day,format_ts}`、`crate::task_ops::link_task`、`crate::log_err_here`、`rumi_core::protocol::{Task,TaskExternalLink}`。被 `tasks.rs`（refresh/refresh_now/draw_list/draw_detail/link_cells）与 `mod.rs`（`request_visible` 294 行、`apply_loaded` 910 行）调用；状态挂 `ui.tasks.notes`，异步结果经 `Note::Notes`（state.rs 61）回灌。

## 本组要点 · 09b（供主文档）

- **聊天转录渲染（transcript.rs）**：核心是「段级缓存 + 行高前缀和 + 二分视口」——`Cache` 以内容签名（正文/宽度/调色板/词条库/已知卡集/链接开关）为键，双预算 `CACHE_LIMIT=8192`、`CACHE_LINES=100_000` 淘汰；`Transcript::window` 只克隆视口内行段，滚动不重排长历史。内容分三态：气泡（仅 Done/Error 定稿出正文，本人右对齐 2/3 宽、他人左对齐 8/10 宽、连发 5 分钟一段或按任务归属连接）、单行系统记录（`✓/X/?`）、按卡归组的折叠通知（`←/↳/<</→` 方向箭头，追问不接展开）。产出五类热区：`NameMark`（点名字补 @）、`ReplyMark`（↩ 引用进输入框）、`AskMark`（⚠ 报错转交 rumi）、`LinkMark`（正文词条）、`NoticeMark`（通知展开）；`RefCheck` 对查无此卡标红、缺失笔记只灰化。
- **词条/链接点击动作（term_links.rs + notes.rs + transcript.rs 协同）**：transcript/notes 产出的热区由 frame/input 换算成屏幕命中；term_links 专管待决 confirmation 词条，URI 形如 `rumi://term/v1/{kind}?task=&question=&version=`（OSC8 下发附 `&source=`），`ACTIVE_QUESTIONS=2` 之前可答、其余排队，`DRAWER_DEPTH=2` 限说明抽屉层数。选项点击先 `confirm_option` 进入 `CONFIRM_WAIT=5s` 二次确认（Enter 提交/Esc 取消/超时撤销），校验「原提出人 + blocked + 未答 + 版本一致」后经 `ClientMsg::TaskAnswer` 发往 Hub；说明/异常/相关位置只查看不执行。外部链接经协议白名单与控制字符校验后交系统浏览器或新终端。notes 详情把词条、待决选项（`Action::NoteAnswer`）、相关任务（`Action::JumpTask`）登记成命中，已登记链接换金色。任务详情的待决选项行（`Detail::AnswerOption`）同样登记 `Action::NoteAnswer` 命中：选项按 `option_style` 着色（默认项加粗、cost 灰字），点击走同一条二次确认作答通道。
- **笔记编辑与 Hub 的交互（notes.rs）**：本模块是**只读**列表 + 详情渲染，不做笔记正文编辑；与 Hub 的交互体现在三处——① 远端/本机双源：`set_remote` 换源清缓存，`request_visible`/`apply_loaded` 用请求 id + 源校验异步列目录/读正文，丢弃陈旧结果；② 笔记↔任务关系：有所连 Hub 时 `remember_note_link` 发 `ClientMsg::TaskLink` 路由到 Hub 账本（跨机时卡不在本进程本地盘），离线无连接才回落 `link_note_to_task`（CLI 同一条 `task_ops::link_task`）本地写，`attach_note_link` 本地即时同步不等 Hub 回推；③ 待决作答统一复用 term_links 的 `ClientMsg::TaskAnswer` 通道。节流 `SCAN_INTERVAL=1s` 避免逐帧扫盘，搜索按 mtime 增量建正文索引、OR 分词且搜索时忽略分类收窄。真正的笔记写入由 agent 笔记工具/Hub 承担，TUI 不另造状态机。

---

本组覆盖 TUI 客户端的四个核心文件：`mod.rs` 是会话事件循环（键盘、网络、任务完成统一为 Note，主循环不 sync 等 LLM）；`input.rs` 是从事件循环拆出的输入职责（按键/鼠标/粘贴分发、输入编辑、历史与点击动作）；`markdown.rs` 把 Markdown 事件流渲染成带样式与可点链接的终端行；`task_view.rs` 负责任务页的分组/筛选等控制语义与详情行序列的构建。绘制本身在同目录其他部位文件（frame/paint/tasks 等），本组不做绘制。

### `src/client/tui/input.rs`（1486 行）
- 读取深度：全文读取（1–1486 行，分页读完：1–588、589–1090、1091–1486）。
- 职责：从事件循环拆出的输入层：把 crossterm 事件转成 Note、按当前 UI 焦点（Mull 抽屉、待决/进展抽屉、任务页、聊天输入）分发按键与鼠标，管理输入框编辑、附件粘贴、历史持久化、复制与点击跳转，以及空闲 Ctrl-C 的二次确认退出。
- 关键类型/函数/常量：
  - 常量：`INPUT_HISTORY_LIMIT = 200`（L6，历史条数上限）；`EXIT_CONFIRM_WAIT = 3s`（L8，Ctrl-C 二次确认窗口）。
  - 历史与按键去重：`InputHist`（L11，items/pos/one_shot）、`OneShotKeys`（L18，iTerm key-release 场景按 held 集合去重，press/release L71/L75）；`load_persisted_history`（L27）/`save_persisted_history`（L42）读写数据目录 `input-history.json`（路径函数 L23）。
  - 事件入口：`is_paste_key`（L80，Ctrl/Cmd+V）、`input_note`（L88，粘贴键转 `Note::Clipboard`）、`spawn_keys`（L1152，独立线程 200ms poll crossterm，注入 SUPER 修饰、过滤非滚动/左键鼠标事件后送 Note 通道）。
  - 粘贴与图片：`paste_text`（L108，CRLF 归一、图片路径附件两侧补空格、光标吸附）、`apply_paste`（L145，按抽屉/追问/确认回答/主输入分流，图片入 `ui.images` 并 `validate_images`）、`submit_images`（L196，图片随 Ask 发送：斜杠命令拒发、outbound 分段校验、`frame_of` 预检、track_chat 记账）。
  - 退出确认：`is_ctrl_c`（L257）、`exit_confirm_wait`（L266）/`expire_exit_confirm`（L272）供主循环取 deadline；`handle_key`（L283–465）是总分发：Ctrl-R 切 Mull、Ctrl-C 先 request_stop 再二次确认退出、复制键、鼠标选择/点击/滚轮、Paste 分流；任何非 Ctrl-C 输入都清掉待确认退出。
  - 复制：`is_copy_key`（L467）、`copy_chat`（L489，优先级：选中文案 > 确认回答草稿 > 追问草稿 > 主输入）、`copy_selection`（L483）、`copy_text`（L528，arboard 写系统剪贴板）。
  - 房间/任务页键位：`room_key_tracked`（L535–868）：任务页 Tab/BackTab 切页并刷新（Tasks/Crons/DeletedTasks 请求）、列表导航与 n/o/空格/d/r/e/t/v/g 等控制键、笔记聊天模式；主输入 Enter 提交（补全命中先应用、断线留稿）、Tab/Ctrl-Space 补全、Shift-Enter 换行、Backspace 移除图片/按附件整体删除、Ctrl-U/W/K/A/E 编辑、Up/Down 走补全或历史 `recall`（L1104）、Esc 请求停止。
  - 点击动作：`click_notice`（L870，折叠通知展开/折回）、`click_link`（L887，词条链接跳卡/跳笔记，Note/Task 先切 Tasks 页）、`notice_key_event`（L914，Ctrl-O 全部展开/折回、t 跳选中通知的卡）、`click_reply`（L975，引用回复）与 `strip_reply`（L997）、`click_name`（L1014）→`insert_mention`（L1028）。
  - 编辑原语：`insert_at`（L1065）、`delete_word`（L1071，附件 tag 整体删）、`byte_at`（L1097，字符光标→字节偏移）、`wheel`（L1126）/`scroll_by`（L1140，上滚离底、下滚到底恢复 follow）。
  - 测试（L1195–1486）：Mull 快捷键不吞字母、Tab 切页才刷任务、TasksPacked 协商、笔记聊天输入/提交/Esc、追问草稿粘贴与复制、选区复制优先等 12 个用例。
- 上下游：`use super::*` 拿 UiState/Note/Inflight 等；依赖同目录 attachments、clipboard、completion、commands、mull、progress、task_followup、tasks、term_links、frame、outbound、activity、mentions、net_apply、transcript，及 `rumi_core::protocol/wire`、arboard、crossterm。被 `mod.rs` 主循环调用（spawn_keys/handle_key/历史读写/exit_confirm），tasks.rs、task_followup.rs、transcript.rs、attachments.rs 复用其编辑与粘贴原语。

### `src/client/tui/markdown.rs`（1263 行）
- 读取深度：全文读取（1–1263 行，分页读完：1–450、451–900、901–1263）。
- 职责：TUI Markdown 渲染管线：用 pulldown-cmark 事件流（经 `DisplayMarkdown` 预处理）生成带样式、悬挂缩进与平行链接数组的 `MdLine` 序列；支持列表/引用/表格/行内样式，叠加词条、@提及、笔记/任务/网址链接，并过滤 emoji。
- 关键类型/函数/常量：
  - 行模型：`MdLine`（L20，spans + hang 悬挂缩进 + 与 spans 平行的 `links: Vec<Option<DictLink>>`，本层只带出链接不动作）；`dim_missing_notes`（L59，把缺失笔记名跨 span 染暗）。
  - 入口：`paint_markdown`（L116）→ `paint_markdown_with`（L122，note_links 开关：笔记阅读页反引号精确命中笔记全名才挂 Note 链接）→ `paint_markdown_with_note_check`（L132–470，主状态机：styles 栈、list_stack、quote_depth、link_stack、TableBuild；Strong 在正文色上抬到 self_corner 纯白、Heading 只加粗+留白不加下划线、Rule 画 `"─".repeat(12)`（L404）、SoftBreak 折叠为空格、数学/HTML 按文本着色）。
  - 行构建：`line_plain`（L473）、`ensure_line_start`/`ensure_newline`/`ensure_heading_gap`（L489/L498/L507，标题前后保证 2 空行）、`write_line_prefix`（L519，引用 `│ ` 前缀 + 列表缩进/序号/`•`/`-` 记号并累计 hang）、`append_text`（L574）/`append_text_line`（L634）。
  - 行内代码与链接：`append_inline_code`（L659，code_bg 底色 + 两侧 pad 空格；反引号内整名笔记/任务号/rule 码整段挂链接）、`inline_code_style`（L726）、`paint_mentions`（L735）、`linked_plain_spans`（L743，任务详情正文专用：只链笔记/任务/网址不高亮普通词条）、`paint_inline`（L796，@提及、`【词条】`、`#词条`、裸链接、词典自动匹配；词条只加下划线不改字色）、`mention_at`（L891，按已知名字最长匹配，否则校验 valid_name）。
  - 表格：`ListState`（L925）、`TableBuild`/`TableRow`（L931/L939）、`flush_table`（L969）、`render_table`（L990，Unicode 边框 ┌┬┐/├┼┤/└┴┘、表头加粗、逐格 wrap_spans 多行对齐）、`fit_columns`（L1066，overhead = 3*列数+1，超宽逐次削最宽列）、`border_line`（L1087）、`align_cell`（L1110，左/右/居中对齐补空格）。
  - emoji 过滤：`strip_emoji`（L1129，可选折叠残留空格）、`consume_emoji`/`consume_emoji_tail`（L1147/L1171，keycap、区域指示符旗、ZWJ 序列、肤色/变体选择符/tag）、判定函数 `is_keycap_base` 等（L1198–1246；emoji 基码位含 0x1F000–0x1FAFF、0x2600–0x27BF 等区间）。
  - 测试（L1249–1263）：笔记全名必须是完整 token（前缀/下划线续接/空名不认）。
- 上下游：依赖 `pulldown_cmark`、ratatui Style/Span、unicode-width，`crate::presentation::{glossary, links, markdown::DisplayMarkdown}`，同目录 `paint::{span_width, wrap_spans}` 与 UiState/dictionary/palette。被 transcript.rs（聊天气泡）、tasks.rs、notes.rs、cron.rs 调用生成可绘制行；产出的 links 由 frame/input 的点击层消费。

### `src/client/tui/mod.rs`（1021 行）
- 读取深度：全文读取（1–1021 行，分页读完：1–524、525–963、964–1021）。
- 职责：TUI 会话事件循环与模块根：声明全部子模块，`run_client` 建终端/通道/UiState，用 `tokio::select!` 汇合键盘、网络、定时器与任务完成事件（统一 Note），管理前台/侧线/后台三槽加语音的执行池、断线重连与 `/hub` 切换、限帧绘制；绘制不在本文件。
- 关键类型/函数/常量：
  - 常量：`WHEEL = 3`（L63，滚轮步长）；`DETAIL_BOTTOM_PAD = 5`（L64）；`RECONNECT_MAX = 6`（L65）；`RECONNECT_STABLE = 8s`（L66，连稳此时长重置失败计数）；`FRAME_MIN = 16ms`（L993，约 60fps 限帧）。
  - 定时器（run_client 内）：version_check 3s（L244）、job_heartbeat 30s（L247，向 hub 上报持有的 job，对抗 180s 租约）、cron_queue_check 5s（L249，排队超 `CRON_QUEUE_GRACE_MS` 的 cron 卡跳过）；thinking 动画 80ms（L367）、progress 抽屉 1s（L371）触发重绘。
  - 模块声明：绘制/呈现侧 activity、attachments、clipboard、composer、detail、dictionary、frame、markdown、notes、outbound、paint、progress、mull、status、suggest、task_followup、task_view、tasks、term_links、transcript（L40–60）；逻辑侧 agents、commands、completion、cron、hub、input、jobs_queue、jobs_run、mentions、net_apply、reconnect、state、terminal（L68–81），并 glob re-use。
  - `run_client`（L98–989）：注册 device_state/TuiJobsCache、RawTerm::enter、spawn_keys、构造 UiState（session=`tui-{pid}-{nid}`、hub_chain 来自 `hub_candidates` 回落链、LocalLimits 只读一次盘）、term_uri Bridge 外部链接入口、LLM 预热；主循环 dirty+`frame_due` 限帧绘制，`tokio::select!`（biased）收 Note。
  - Note 处理：`Key`（handle_key 后处理 want_reload/want_update/stop_side/stop_queued/want_join/want_reconnect/hub_switch，历史长度变化即落盘）；`Boot`（成功换 net_tx/net_loop、切 hub 时清缓存写 prefer-hub、pump_job/pump_backgrounds、重放 pending_sends；失败记 conn_error 并 schedule_reconnect）；`Srv`（Job 按 voiced/DM/后台/前台 admit 分派：Skip/Queue/Start/Side；Followup 吸收进槽位、Cancel 停各槽、Cleared 丢弃对应工作；McpConfig 导入）；`Down`（挂起在途、语音回队、气泡置 Error、排重连）；`JobIdle/SideIdle/VoiceIdle`（清槽后 pump 前台/后台/侧线）；`TermOpen/Clipboard/Notes/Update`。
  - 帧闸：`frame_due`（L996）/`frame_wait`（L1001）；`handle_cmd`（L1007，转发 commands::handle_cmd）；`apply_update_result`（L1016）。
- 上下游：依赖 crossterm/ratatui/tokio，`rumi_core::protocol/wire`，`crate::{agent::llm, cli::ensure_hub, client::{execution, mention, run_log, theme, device, term_uri}, ledger, limits, update, device_state}`。入口被 `src/cli/mod.rs` L216 调用（返回值决定是否重启进程）；作为模块根向所有 tui 子模块提供 UiState/Note 等共享类型（state.rs 定义）。

### `src/client/tui/task_view.rs`（1064 行）
- 读取深度：全文读取（1–1064 行，分页读完：1–450、451–900、901–1064）。
- 职责：任务页的控制动作语义（P3）与详情呈现（P5）：状态分组/筛选/列表行、空格键动作映射，以及把 Task+steps+live 进展组装成按层次着色的 `Detail` 行序列（目标、追问、验收、步骤、决策、结果、执行态元信息）；tasks.rs 只做布局接线与配色。
- 关键类型/函数/常量：
  - 列表语义：`group`（L8，blocked→0 待决、running 等→1、queued/planned/scheduled/paused→2、其余→3）；`Filter`（L20，Active/Ended/Deleted，label L28 / matches L38）；`list_glyph`（L48，?/●/○/×）；`pending_confirmation`（L57）；`list_status`（L64，无待决的 blocked 归 paused、`[WIP]`+queued 归 planned）；`ended`（L76，accepted 或执行终态）；`GROUPS = ["待决","运行中","待开始","已结束"]`（L81）；`ListRow`（L85）与 `list_rows`（L92，组头+空行+任务行及行号映射）。
  - 详情模型：`Detail` 枚举（Head/Title/Goal/Markdown/Result/Addition{source,job_id,round,text,last}/Progress/Body/Meta/StepsStart/Step/AnswerSubmit/AnswerOption{index,label,cost,is_default}/Blank）；`external_link_label`（L157，llm/pr/branch 缺省标签）。
  - 步骤辅助：`execution_stopped`（L177）、`active_running_step_index`（L182，后面还有已完成步则不算 active）、`is_inline_step_outcome`（L200）/`step_outcome`（L210）、`span`（L220，耗时 >60_000ms 才显示秒）、`visible_step_line`（L242，滤 acceptance_done/闭环继续）、`normalize_goal_markdown`（L249，目标/范围/验收/禁区/步骤前缀转 `###` 小节）、`waiting_targets`（L277）、`decision`（待决/已提交/已撤回三态；待决时格式化问题标题＋正文＋逐项 AnswerOption，无步骤卡也直接渲染）。
  - 追问与结论：`next_addition`（L353，解析 `MARKER = "\n\n新增要求（来源 "`（L354），支持「第 N 轮」）、`goal`（L376，追问段去重复前缀）、`parse_update_check`（L417，`[来源 … 第 N 轮]` 验收依据）、`SUPERSEDED_RESULT = "上一轮结论已作废，等这一轮结束再更新"`（L426）、`append_result`（L428）、`superseded_by_addition`（L447，只看轮次事实：有追问且本轮非 done/failed/cancelled/not_executed 终态则旧结论作废）。
  - 主入口：`events_detail`（L468，只读事件列表）；`detail`（L504–839）：标题+状态、目标与追问（配验收依据）、blocked/paused/failed 时展示执行者原报告 delivery_result、验收清单（通过/未通过/未验证计数）、范围与禁区、阻塞原因、逐步渲染（active 步接 live 进展、历史决策、当前待决）、live 无归属步时虚拟下一步、结果段（含作废说明）、底部只留排队/等待/资源/依赖四类执行态 meta。
  - 控制动作：`toggle_action`（L841，空格键：running→Pause、paused/blocked→Resume、planned/queued/cancelled→Start；预约只读、待决先答）。
  - 测试：待决分组只认活确认、待决详情列出可点选项（默认项标记/cost 保留）、多行标题压平、底部只留执行态、blocked 交付与部分验收分开、追问作废旧结论/终态恢复显示等用例。
- 上下游：依赖 `crate::ledger::{step_summary, task::TaskStatus, control, format_ts}`、`rumi_core::protocol::{Task, TaskAction, TaskConfirmation, TaskStep, StepStatus, acceptance_checks}`，同目录 `net_apply::normalize_step_progress_text`、`cron::is_booking`。被 tasks.rs（列表/详情布局与配色）、notes.rs、cron.rs、transcript.rs、commands.rs、status.rs 消费；本身无 IO、纯函数便于测试。

## 本组要点 · 09c（供主文档）

- **事件循环结构**（mod.rs）：一切皆 Note——键盘线程（input::spawn_keys，200ms poll）、net_loop 的 Srv/Boot/Down、任务完成 JobIdle/SideIdle/VoiceIdle、外部终端链接 TermOpen、定时器全部汇入一个 unbounded 通道，`tokio::select!(biased)` 单点消费；主循环不 sync 等 LLM。执行池分前台 inflight、侧线 side、后台 backgrounds（上限来自 LocalLimits 配置快照）与 voices 语音槽，Job 按 admit 规则 Start/Queue/Side/Skip；30s 心跳对抗 hub 180s 租约，5s 检查跳过超时 cron 排队卡。绘制与事件解耦：dirty 标记 + FRAME_MIN=16ms 限帧（约 60fps），滚轮/键盘高频事件合并成一帧。断线重连指数退避（RECONNECT_MAX=6，连稳 8s 重置），`/hub` 切换先登记后连、连上才换链清缓存。
- **输入编辑与命令分发**（input.rs）：handle_key 按焦点层层短路——Mull 抽屉（Ctrl-R）> Ctrl-C（先停任务，无可停则 3s 窗口二次确认退出）> 复制 > room_key_tracked（待决确认、进展/待决抽屉、任务页控制键 n/d/r/空格/Tab 等）> 主输入编辑。编辑以字符光标 + byte_at 换算，附件 tag 作为整体删除/移动/吸附；Enter 提交先应用补全命中，断线留稿；历史 200 条持久化到 input-history.json。鼠标支持选区复制与四类点击（通知展开、词条跳卡/笔记、引用回复、名字@提及）。命令解析在 commands 模块，本层只分发。
- **Markdown 渲染管线**（markdown.rs）：DisplayMarkdown 预处理 → pulldown-cmark 事件流 → 样式栈/列表栈/引用深度/链接栈状态机 → `MdLine{spans, hang, links}` 序列；links 与 spans 平行，渲染层只携带 DictLink 不执行动作，点击由 input 层消费。行内叠加 @提及、`【词条】`/`#词条`、词典自动链接与裸链接（词条只加下划线）；反引号内整名笔记/任务号整段可点；表格按 3*列+1 边框开销自适应削宽、逐格换行对齐；emoji（含 ZWJ/旗帜/keycap 序列）统一过滤。
- **任务视图**（task_view.rs）：纯函数层，列表按 待决/运行中/待开始/已结束 四组 + 活跃/已结束/最近删除筛选；详情把卡组装成 Detail 行序列：目标置顶、追问「新增要求（来源 …）」按轮次配对验收依据、验收清单计数、步骤接 live 进展、待决三态、追问后旧结论作废（只看轮次终态事实，不从文本反推）、底部只留排队/等待/资源/依赖。空格键动作映射（Pause/Resume/Start）在此定义，预约与待决卡有守卫。

---

本组覆盖 TUI 客户端里七块相对独立的职责：`/hub` 命令的候选列表、懒探测与切换（hub.rs）；一次提交从发出到收口的活动追踪与执行池展示（activity.rs）；「琢磨」词云面板的状态机、绘制与星图布局（mull.rs 及 mull/starfield.rs）；输入框的 `/`、`@`、`#` 补全（completion.rs）；Mulling 定时段的列表、详情与预约行（cron.rs）；以及所有 `ServerMsg` 落地为气泡与页面状态的总入口（net_apply.rs）。它们共同体现 TUI 的口径：主循环只读缓存不做阻塞 IO，网络回执按 id 对账，历史与实时消息走同一条落地路径。

### `src/client/tui/hub.rs`（889 行）
- 读取深度：全文读取（1–889 行）。
- 职责：实现 `/hub` 命令：无参列出当前连接、候选链 fallback 与 Tailscale 发现节点（可达性读上一轮后台探测缓存）；带参登记一次切换目标，真正切换由主循环执行。切换只换地址与口令、目标链仍交给 `spawn_boot`，失败留在原 hub 不静默降级；成功后按配置优先级写回 prefer-hub.json 并清掉旧 hub 的全部本地缓存。
- 关键类型/函数/常量：
  - 常量：`USAGE`（L14，用法文案）、`NO_CURRENT_HUB`（L15）、`PEEK_TIMEOUT = Duration::from_millis(400)`（L18，单跳 TCP connect 超时，注释口径 300–500ms）。
  - 切换登记：`HubSwitch { chain }`（L21）与 `label()`（L27）；`command()`（L323，`/hub` 入口：无参 report+start_peek，带参校验后写 `ui.hub_switch`）；`parse_target()`（L373，host / host:port / `[v6]:port` / 裸 IPv6 四种写法，非法即报用法）、`parse_port()`（L403，1–65535）；`candidate_for()`（L412，端口缺省沿用链上同主机或 `DEFAULT_HUB_PORT`，口令按链上已知→本机 hub.token→当前口令的顺序解析）。
  - 可达性口径：`Reach` 三档枚举 Online/Offline/TokenUnverified（L37，「在线/离线/口令未验」，端口通不等于鉴权通过）；`chain_reach()`（L172）、`paren()`（L184，没探过只写口令有无，不编第四档）、`has_token()`（L314）。
  - 懒探测：`HubPeek { running, reach, nodes }`（L55，仅内存缓存，不碰 prefer-hub.json）；`start_peek()`（L269，同时只起一个 `hub-peek` 后台线程，tailscale 快照＋逐跳 TCP connect）；`RunFlag`（L304，Drop 时复位 running，panic 也能再探）；`peek_targets()`（L229，链上每跳＋仅发现的在线节点按地址去重，发现节点探 `DEFAULT_HUB_PORT`）；`probe_port()`（L258，只 connect 不握手不发 token）。
  - 报告与收尾：`report()`（L72，三段 Markdown：当前 Hub／已配置 fallback／Tailscale 发现，附探测口径与用法）；`candidate_status()`（L159）、`connected_candidate()`（L167）、`chain_refers_to()`（L192，主机名/MagicDNS/IP 命中即算链上已有）、`discovered_line()`（L197，每行带「未验证」）、`short()`（L219，降级原因只留首行 120 字符）；`after_switch()`（L456，显式 `--host` 或合并配置 prefer_hub 节优先时不写文件并点名改哪处）；`clear_cache()`（L482，气泡、任务/cron/笔记页、设备、执行端、选区、进度全清，候选链不清）；`say()`（L504，落一条系统气泡）。
  - 测试（L522–889）：三段分组、口令未验、DNS 名回退、tailscale 降级、超时判离线、200 节点渲染 <50ms 预算、目标去重、参数解析、口令复用、写回口径、清缓存、无参只回执等 16 个用例。
- 上下游：依赖 `crate::client::device`（HubCandidate、DEFAULT_HUB_PORT、hub_candidates、local_hub_token、save/load_preferred_hub、valid_hub_host）、`crate::integrations::tailscale`（peer_nodes、PeerNode）、`crate::config`（PREFER_HUB、CONFIG_FILE）、`crate::data_dir()`；`mod.rs` 以 `use hub::*` 并入主循环（登记后的切换与 `after_switch`/`clear_cache` 由连接流程调用），`commands.rs` 派发 `/hub` 到 `command()`。

### `src/client/tui/activity.rs`（831 行）
- 读取深度：全文读取（1–831 行）。
- 职责：追踪「一次用户提交」的生命周期（等待收件→已收件→关联执行 job→终态收口），据此决定输入框上方活动行显示什么、哪些过程气泡该露出；并把 Hub 下发的 TaskPool 渲染成执行池占用图（旧 hub 单行槽位、新 hub 按设备身份分格，另有版本号下方竖排的设备行）。
- 关键类型/函数/常量：
  - 提交状态机：`Submission { scope, peer, local_id, id, active_job, settled_jobs, stop_requested, stop_sent }`（L10）；`message_id()`（L21，`chat-v1-<epoch>-<hash>` 或 `<nid>-<hash>`）；`sending()`（L31，落 Human 气泡并登记提交）；`acknowledged()`（L63）；`forget_submission()`（L73）；`sync_submission()`（L84，settled/终态即清）；`settle_submission()`（L124，按 TaskPool turns 的 submission_id↔job_id 对账，终态 Done/Error/Accepted/Blocked 收口）；`job_matches_submission()`（L184）；`active_submission_job()`（L192）、`submission_job()`（L202）；停止三件套 `pending_stop()`（L214）、`request_submission_stop()`（L221）、`submission_stop_sent()`（L227）。
  - 展示判定：`submission_bubble()`（L233）、`submission_status()`（L271，三档文案：「等待 Hub 收件」→「正在理解请求」（已收件未关联 job，覆盖 @执行器语义路由与派单排队）→气泡 status 或「处理中」）；`latest_dialogue()`（L289）；`show_process()`（L306，Thinking/Streaming 过程气泡只对最新对话露出，未知关联（旧 hub）不复活历史工作）；`pool_bubble()`（L334）、`pool_active()`（L355）。
  - 活动行与扫光：`pool_line()`（L366，输入框上方一行：设备占用＋工作状态）；`spotlight_spans()`（L393，加载行扫光：周期 `n + 8`（L397），帧位 `now_ms() / 80` 即每 80ms 走一格（L398），亮度按与亮心距离分五档，重绘不加速）。
  - 执行池渲染：`pool_spans()`（L420，有 devices 走新路径否则 legacy）；`legacy_pool_spans()`（L431，●/○ 槽位单行）；`pool_device_cells()`（L458，按设备身份 `owner/device`（node）分组，旧 hub 无 node 回退机名，避免同机双 agent 名字串位闪烁）；`device_cell_spans()`（L510）；`device_pool_spans()`（L543）；`pool_device_lines()`（L578，一设备一行右对齐挂版本号下方，仅有任务在跑时出现，空闲整块不画）。
  - 测试（L614–831）：同机双 agent 归属、24 轮乱序快照配对恒定、旧 hub 机名回退、已收件显示「正在理解请求」、TestBackend 验证设备行位置与右对齐、空闲隐藏设备块。
- 上下游：依赖 `rumi_core::protocol`（Phase、Scope、TaskPool、TaskPoolDevice、nid、now_ms、device_agent_target）、`super::{paint, visible, Bubble, Kind, UiState}`、`transcript::working_line`、`tasks::Page`；被 `net_apply.rs`（acknowledged/settle/sync）、`commands.rs`/`input.rs`（sending、stop）、`transcript.rs`（show_process、latest_dialogue）、`frame.rs`（pool_line、pool_device_lines）使用。

### `src/client/tui/mull.rs`（810 行）
- 读取深度：全文读取（1–810 行）。
- 职责：「琢磨」词云面板：从 Hub 拉取 Loop 待审批意图（LoopIntents），把选中意图与常驻词「反思」连线发起 Mull 请求，展示带可回读依据（账本卡/笔记/git）或标注为推断的联结结果；详情页内可批准（a）/拒绝（x）意图。面板是纯 UI 状态机，网络收发经 mpsc 通道与 `net_apply` 回执对账。
- 关键类型/函数/常量：
  - 常量：`PADDING: u16 = 2`（L21）；`INSTRUCTION`（L22–23，Mull 提示词模板：用「{{词A}}」审视「{{词B}}」，给出具体可验证的改进建议）。
  - 状态：`State { open, pending, selected, details, scroll, review, run, result, status, hits }`（L26）；`Run { request, intent, started }`（L39）；`select()`（L50，换选中即清结果/详情/滚动）；`animating()`（L60，星图动画驱动条件）；`disconnected()`（L69，重置但保留 open）；`sync()`（L77，按 id 保留选中）；`reviewed()`（L99，审批回执对账，成功文案「Loop 已启用」/「提案已拒绝」）；`finished()`（L115，按 request id 对账，区分「已挂可回读依据」/「推断，未挂可回读依据」）。
  - 请求：`mull()`（L138，组 `MullTerm` 对：REFLECTION 常驻词＋意图（trigger 截 100、goal 截 200），发 `ClientMsg::Mull`）；`toggle()`（L188）；`request()`（L193，发 `ClientMsg::LoopIntents`）；`review()`（L204，发 `ClientMsg::ReviewLoopIntent`，须先开详情）。
  - 交互：`key()`（L226，Esc 分层退出、r 刷新、Enter/空格琢磨、i 详情、详情内 a/x 审批与 ↑↓ 滚动、星图内方向键/hjkl 导航与 Tab/BackTab 循环焦点）；`mouse()`（L259，点词条即选中并琢磨，滚轮 ±3 行（L270–271））。
  - 绘制：`draw()`（L276，居中弹窗宽上限 140（L285）、高上限 44（L289）；stage 宽 ≥78 时左星图右侧栏（L335），侧栏宽 `(width/3).clamp(28, 42)`（L336），窄屏星图/详情互斥）；`draw_details()`（L353，联结 insight＋依据行「依据[账本卡/笔记/git]」＋意图触发/目标/允许动作/来源，逐 span 折行）；`draw_dock()`（L453，意图名＋状态行＋快捷键帮助）；`draw_line()`（L507）。
  - 测试（L520–810）：Enter/空格单飞与乱序回执忽略、星图点击命中与布局稳定（TestBackend 160×54）、窄屏结果不挪布局、审批须开详情且等确认、依据/推断两档标注。
- 上下游：依赖子模块 `starfield`、`rumi_core::protocol`（ClientMsg、LoopIntent、MullTerm/MullKind/MullLink/MullEvidenceKind）、`crate::mulling`（LABEL_MAX、REFLECTION）、`super::{Palette, UiState, paint}`、tokio mpsc；`frame.rs` 调 `draw`，`mod.rs` 主循环调 `request`/`key`/`mouse`/`toggle`，回执由 `net_apply.rs` 转 `sync/reviewed/finished`。

### `src/client/tui/mull/starfield.rs`（290 行）
- 读取深度：全文读取（1–290 行）。
- 职责：琢磨面板的星图视图：把待审批意图布局成可分页的「星座」标签（含常驻词「反思」锚点），用 Braille canvas 画背景星点、轨道、选中星与「反思↔意图」的弧形连线及运行中的流光动画；同时提供空间方向导航与鼠标命中区（写回 `state.hits`）。
- 关键类型/函数/常量：
  - 导航：`move_focus()`（L14，Tab 循环）；`navigate()`（L21，方向键按「前向距离＋3×横向偏移」找最近邻，找不到退化为循环焦点）。
  - 布局：`clips()`（L47，按显示宽度截断加 …）；`Label { intent, rect, text }`（L67）；`labels()`（L73，列数 `width/20`（L74），行距按高度 4/3/1 三档，容量分页、锚点占位；位置由篇名 hash 散布但布局对同一数据确定，结果到达不挪星）。
  - 绘制：`draw()`（L124，标题行「星图 NN 意图 / NN 联结」；背景星点密度 `面积/5` 上限 260（L178），两条轨道参数 (0.34,0.32)/(0.46,0.55)；选中星画十字 flare；运行中流光沿弧线走，周期 `elapsed % 1050` ms（L213）；标签反显加粗）；`arc()`（L268，抛物线弧，抬升 `(dx*0.18).clamp(3., 12.)`（L269））；`thread()`（L277，16 段折线画弧（L279））。
- 上下游：依赖 `super::{draw_line, Palette, State, REFLECTION}`（mull.rs）、ratatui canvas/Braille、unicode-width；仅被 `mull.rs` 的 `draw()`/`key()` 调用，命中区供 `mull.rs::mouse()` 使用。

### `src/client/tui/completion.rs`（778 行）
- 读取深度：全文读取（1–778 行）。
- 职责：输入框补全引擎：按光标所在词识别四类槽位——`/` 命令、`@` 提及（执行器或裸 @ 人名）、`/name` 参数人名、`#` 词条/笔记——生成候选（Hit）并支持 Tab 应用与循环选择。`#` 路合并词条库（R- 且 entry:true）与 R-/P-/A- 笔记篇并按 mtime 新→旧排序、同篇去重；`@` 边界与发送侧 `locate_mention` 一致（中文紧贴触发、ASCII 紧贴如邮箱不触发）。
- 关键类型/函数/常量：
  - 类型：`Hit { show, hint, replace, start, end }`（L16）；`Slot` 四变体 Cmd/At（含 bare）/Name/Hash（L24）。无模块级数值常量（测试常量 `BASE_SECS = 1_700_000_000` 在 L462）。
  - 入口与应用：`complete_input()`（L6，Tab：应用选中项；无名且空输入时补 `/本机名`）；`hits()`（L48）、`hits_for()`（L59）；`pending_completion()`（L286，供suggest预览）；`selected()`（L296）；`apply_hit()`（L305，按字符位换算字节区间替换）；`sync_comp()`（L314，槽位 key 变化即重置 comp_i）；`already_complete()`（L266，唯一候选已打全就不再弹）。
  - 各路候选：`cmd_hits()`（L128，COMMANDS 表前缀过滤，未命名时 name 优先）；`hash_hits()`（L81，词条＋笔记两路合一，词条形态 `#词条名` 优先占位去重）；`by_recency()`（L115，mtime 降序→篇名升序→无 mtime 表行最后）；`agent_hits()`（L208，来自 `mentions::executor_names`，rumi 标「会话助手」）；`peer_hits()`（L227，在线人名去重排序）；`name_arg_hits()`（L163）、`host_hit()`（L175）、`naming_arg()`（L203，`/名称`|`/name`）。
  - 槽位识别：`slot()`（L334，行首 `/`；`@` 前缀或词内光标前最后一个 `@`（前一字符非 ASCII 名字字符才触发）；`#` 前缀；name 命令后的裸词）；`word_bounds()`（L389）；`gap_name_slot()`（L401，`/name ` 后空白处也开列）；`name_cmd_before()`（L430）、`is_name_cmd()`（L452）。
  - 测试（L457–778）：房间 @ 只列执行器不列人/设备/别名、中文紧贴 @ 触发且与发送侧边界一致、邮箱形态不触发、mull 不是斜杠命令、退役命令不出现、`#P-` 摘要 hint、窄窗口单行截断、mtime 排序、表行垫底、A- 空库、词条/笔记同篇去重、词条不丢。
- 上下游：依赖 `super::commands::{Command, COMMANDS}`、`super::mentions::executor_names`、`super::dictionary`（entry_completions/note_completions、ENTRY_PREFIX、HASH_PREFIXES）、`crate::client::mention::name_cont`、`rumi_core::protocol::is_rumi`；`mod.rs` 以 `use completion::*` 并入，`input.rs`（Tab/光标）、`suggest.rs`（候选清单渲染）使用。

### `src/client/tui/cron.rs`（768 行）
- 读取深度：全文读取（1–768 行）。
- 职责：Mulling（Tasks 页）定时段：展示 Hub `ServerMsg::Crons` 下发的定时任务列表与详情（状态、下次运行、目标/步骤、最近运行历史、关联任务卡链接），支持选中、滚动与停用/继续（仅创建者本人）；另把 24 小时内将运行的启用项合成只读「预约行」混入任务列表的待开始组。
- 关键类型/函数/常量：
  - 常量：`BOOKING_WINDOW_MS: i64 = 24 * 3600 * 1000`（L16，预约窗口 24 小时）；`BOOKING_PREFIX = "cron:"`（L17，预约行 id 前缀）。
  - 状态：`State { items, selected, offset, list, list_max, detail, detail_scroll, detail_max, hits }`（L20）；`sync()`（L33，按状态组→名字→id 排序，选中项失效则回首条）；`name_of()`（L53）、`current()`（L60）。
  - 预约行：`bookings()`（L81，启用且 `next_run` 在 now+24h 内、过期宽限 60_000ms（L88），合成 status="scheduled"、source="cron" 的只读 Task）；`is_booking()`（L136）；`due_in()`（L71，分钟/小时倒计时，60_000ms 换算（L72））；`hhmm()`（L66，走 `ledger::format_ts`）。
  - 状态口径：`status_text()`（L150，已暂停（原因）/运行中/有问题（原因）/启用）；`problem_reason()`（L166，最近一次 failed/blocked 或 fail_streak>0 必须显示有问题，原因截 60 字符（L183））；`status_style()`（L188，问题红、暂停金、await_confirm 金、started accent）；`list_status()`（L206，映射 paused/blocked/running/scheduled 供分组）。
  - 运行历史：`run_rows()`（L220，相邻同因 no_change 且无卡号的 schedule/catchup 合并计数 ×N）；`run_label()`（L241，ok/checked/no_change/progress/blocked/failed/started/skipped/stopped/await_confirm 的中文标签）。
  - 绘制：`list_row_count()`（L257）；`append_markdown()`（L265）/`append_markdown_indented()`（L283，缩进折行）；`draw_list()`（L307，分组头 sticky、滚动跟随选中、行点击登记 `Action::JumpCron`、滚动条）；`draw_detail()`（L423，头部元信息＋试跑/连续未推进提示＋「链接」节（关联卡带卡名）＋目标/步骤 Markdown＋最近运行；运行行与链接行按可见行号登记 `Action::JumpTask`；footer 仅「停用/继续」）。
  - 交互：`open()`（L141，切到 Tasks 页 Cron 焦点并可选选中某条）；`move_selection()`（L615，环形）；`toggle_key()`（L632，owner 校验后发 `ClientMsg::CronControl` Pause/Resume）；`key()`（L657，↑↓ 选择、PageUp/Down/Home/End 滚详情）。
  - 链接节：`link_row()`（L673，`› 卡名 · 卡 卡号`，卡名空白回退只卡号）；`linked_task_ids()`（L681，runs 逆序去重）。
  - 测试（L693–768）：关联卡新→旧且唯一、无卡号不出链接、卡名优先/空白回退、trim 口径。
- 上下游：依赖 `rumi_core::protocol`（ClientMsg、CronAction、CronItem、CronRunItem、Task、Scope、RUMI）、`super::tasks`（set_page、Page、ListFocus、Action）、`super::task_view`（group/list_rows/list_glyph）、`super::{detail, markdown, paint, progress::TaskIndex}`、`crate::ledger::format_ts`；`tasks.rs` 调绘制与按键，`net_apply.rs` 经 `tasks.sync_crons` 喂数据，`task_view`/通知行用 `bookings`/`is_booking`/`name_of`。

### `src/client/tui/net_apply.rs`（723 行）
- 读取深度：全文读取（1–723 行）。
- 职责：网络消息落地总入口：把每条 `ServerMsg`（及重放的 `Hist`）转成 TUI 状态——气泡增改、任务/cron 页同步、执行池更新、提交对账、改名/在线名单/清屏等。核心口径：同 id 消息幂等更新同一颗气泡；终态气泡「归档」到活动气泡之前（park_above_live）；历史与实时走同一条 apply 路径，旧记录缺 tag 时按协议级 legacy 前缀回退归类。
- 关键类型/函数/常量：
  - 请求与清屏：`tasks_request()`（L5，按能力选 TasksPacked/Tasks）；`apply_cleared()`（L13）/`bubble_in_clear()`（L24，Room 全清、Dm 只清对应对端）。
  - 兼容与去重：`soft_tag()`（L35，旧记录无 tag 走 `protocol::legacy_tag/legacy_task_id`）；`seen_hist()`（L51，按 id/文本+ts/相位+turn 统计判重，自己待发的消息不算已见）。
  - 主分派 `apply_server()`（L98–500）：MullResult/LoopIntents/LoopIntentReviewed → mull 状态机；TaskMerged/Sys → 系统气泡；Tasks/TasksPacked（解压失败只 toast）→ task_pool＋tasks.sync＋sync_submission；DeletedTasks/TaskDetail/Crons → 任务与定时页；TaskAnswerReceipt/TaskAnswerWithdrawReceipt → 回执与撤回 toast；Ok → 登录快照（名字、epoch、peers/agents/devices/backends、房间与 DM 历史回放）；Err/ChatRejected → toast＋恢复待发输入；Presence/Name（改名同步旧气泡 from 并 save_name）；Msg → 自己消息对账 pending_send＋acknowledged，同 id 重投只改原气泡（补 tag/task_id），人名非法来源归执行器通知；Prog → settle_submission 后按相位更新：Streaming 追加、Replace 整体替换、Done/Error 收口归档，「断线取消」/STOPPED 前缀的 Error 把已有正文的气泡转 Done 保留正文，Thinking/Note 只更新工作状态；DeviceUpdate/Plan/Job/Compact 等执行端专属消息在此忽略。
  - 工作状态文案：`work_status()`（L502，「当前：」主行＋步骤结果轨迹最多 6 条（L538）＋「接下来：」最多 3 条（L575）、每条截 96 字符（L578））；`is_step_result_line()`（L584，`名 · 完成/失败/过/未确认` 形态）；`normalize_step_progress_text()`（L597，走 `ledger::step_summary::progress_text`）。
  - 落地辅助：`park_above_live()`（L605，插到活动气泡之前，`transcript::insert_at_before_live`）；`apply_hist()`（L613，四种 Hist 转对应 ServerMsg，Prog 的 turn 统计剥离旧后缀并组 TurnDetails）；`dm_peer()`（L709）；`visible()`（L720，Room 或带执行器会话 tag 的 Dm 才可见）。本文件无模块级常量。
- 上下游：依赖 `super::*`（UiState、Bubble、Kind、transcript、commands 的 restore_pending_send/save_name 等）、`rumi_core::protocol`（ServerMsg、Hist、Phase、Scope、unpack_tasks、legacy_tag、TurnDetails、STOPPED、TAG_EXECUTOR）、`super::activity`、`crate::ledger::step_summary`、`crate::agent::tools::task::set_owner`；`mod.rs` 以 `use net_apply::*` 并入主循环（网络读线程与重连回放调 apply_server/apply_hist），`mull.rs` 测试亦直接调用。

## 本组要点 · 09d（供主文档）

- **连接管理（hub.rs）**：`/hub` 无参只读上一轮缓存并触发单线程后台探测（tailscale 快照＋每跳 400ms TCP connect），主循环零阻塞；可达性严格三档（在线/离线/口令未验），端口通≠鉴权通过，发现节点一律标「未验证」。带参切换只是登记 `HubSwitch`，真正换链仍走 `spawn_boot` 的逐跳语义；失败留原 hub 不降级；成功按「显式 --host 不写 / 合并配置 prefer_hub 节优先 / 否则写 prefer-hub.json」三档写回，并整体清空旧 hub 的气泡与页面缓存。
- **网络落地（net_apply.rs）**：所有 ServerMsg 与历史 Hist 共用一条 apply 路径；消息按 id 幂等（重投只改原气泡），终态气泡 park 到活动气泡之前保持「历史在上、活动在下」；Prog 相位驱动流式追加/替换/收口，断线取消与用户停止保留已有正文转 Done；旧记录靠协议级 legacy 前缀回退归类，不在 TUI 侧另造话术协议。
- **活动与进度（activity.rs＋work_status）**：一次提交的状态机以 TaskPool turns 的 submission_id↔job_id 对账收口，未关联 job 时显示「正在理解请求」避免假卡死；过程气泡只对最新对话露出，未知关联不复活历史工作。执行池按设备身份 `owner/device` 分组防同机多 agent 串位，旧 hub 回退单行槽位；活动行扫光按真实时钟 80ms 一格，重绘不加速。
- **琢磨面板（mull.rs＋starfield.rs）**：纯 UI 状态机＋mpsc 请求/回执对账（乱序回执忽略）；「反思」常驻词与 Loop 意图连线发起 Mull，结果区分「已挂可回读依据（账本卡/笔记/git）」与「推断」；审批必须先开详情且等 Hub 确认。星图布局由数据 hash 决定、结果到达不挪星，Braille canvas 画星点/轨道/弧线流光（1050ms 周期）。
- **定时面板（cron.rs）**：数据只来自 `ServerMsg::Crons`；启用但最近失败／受阻或连续未推进必须红色「有问题」带原因；24 小时内的下次运行合成 `cron:` 前缀只读预约行混入任务待开始组；详情「链接」节与运行历史行都可点击跳任务卡；停用/继续仅限创建者，经 `ClientMsg::CronControl` 发往 Hub。
- **补全（completion.rs）**：`/`、`@`、`#`、name 参数四类槽位统一 Hit 模型；`@` 触发边界与发送侧路由完全一致（中文紧贴触发、邮箱形态不触发）；`#` 合并词条与笔记两路、同篇去重、mtime 新→旧，全部在本地词典/COMMANDS 表上做，不发网络请求。

---

本组覆盖 TUI 的「命令与出站」「绘制管线」「本地队列与执行」「重连与状态」四条线：`commands`/`outbound`/`mentions` 负责斜杠命令分发和带来源清单的消息发送；`frame`/`paint`/`detail`/`composer`/`suggest`/`status` 负责整帧拼装、折行留白与底栏提示；`jobs_queue`/`jobs_run`/`reconnect` 负责本地执行队列、任务起跑与断线重连；`task_followup`/`dictionary`/`attachments`/`clipboard`/`terminal` 等提供追问、词条、图片路径标签与终端能力。所有模块都是 `src/client/tui` 内部（`pub(super)`）实现，共享 `state.rs` 的 `UiState`，通过 `ClientMsg`/`ServerMsg` 与 Hub 通信，不另造状态机。

### `src/client/tui/commands.rs`（708 行）
- 读取深度：全文读取（1–708 行，分 1–360、361–708 两段）。
- 职责：从事件循环抽出的斜杠命令分发与聊天发送入口：解析 `/name /hub /executor /stop /clear /reconnect /restart /reload /update /quit`，管理待确认发送帧（pending_send）的登记、退回与重连重放，以及 Esc/Ctrl-C/命令三种来源的停止请求。
- 关键类型/函数/常量：`enum Command`（L9，10 个命令）与注册表 `COMMANDS: &[CommandEntry]`（L24，含中文别名 `名称`、`q`）；`Command::parse`（L63）；`StopSource{Esc,CtrlC,Command}`（L70）、`StopTarget{Job,Task}`（L76）、`StopResult`（L81）；`request_stop`（L146，优先停活动提交→选中可停任务→本地 inflight）、`send_pending_stop`（L199）；核心入口 `handle_cmd`（L215，未知命令且未起名时当作 `/name`；退役命令走 `hub::retired_command`；自由文本经 `mentions::agent_route` 语义路由）；`restore_draft`（L311）、`restore_pending_send`（L318）、`restore_pending_sends`（L344）；`replay_pending_sends`（L350，重放条件：同 chat_epoch 前缀 `chat-v1-<epoch>-`、同 owner、30 秒内且过 `outbound::replay_check`）；`send_chat`（L381）→`queue_chat`（L399，先 `payload.check`）→`track_chat`（L428）；`set_name`（L448，禁用 `rumi` 系统名）；`hand_error`（L483，点击错误标记丢给 rumi）、`send_ask`（L512）、`chat_message`（L524，`ClientMsg::Say{ask:true}`）。测试（L534 起）覆盖同 Hub 重放、拒收退回、防篡改回执。
- 上下游：依赖 `outbound`（拼装校验）、`mentions`（路由）、`activity`（提交跟踪）、`tasks`/`task_view`（可停目标）、`hub`（/hub 命令与退役命令）、`notes`（笔记引用）、`commands::executor` 子模块、`crate::executor`、rumi-core 协议；被 TUI 事件循环（mod.rs 键盘/鼠标处理）与 `net_apply`（拒收/重连）调用。

### `src/client/tui/commands/executor.rs`（110 行）
- 读取深度：全文读取（1–110 行）。
- 职责：`/executor new <id> [职责]` 的实现：在数据目录 `executors/<id>/` 下脚手架生成执行器实例（executor.json、adapter.py、duty.md），只生成不启动、不覆盖已有实例。
- 关键类型/函数/常量：`USAGE`（L4，用法文案）；`ADAPTER`（L5，Python 适配器模板，`EXECUTOR_API = 1`，默认 `raise ExecutionError` 未实现）；`create(data, arg)`（L15）：ID 校验（1–24 个小写字母/数字/连字符、字母数字开头、`rumi_core::protocol::valid_name` 排除保留名）、查重（`executor::is_registered_active`/`is_archived_name`）、Unix 下目录权限 0o700、`File::create_new` 防覆盖写三个文件。测试（L80 起）验证多实例生成、不覆盖、非法 ID 拒绝。
- 上下游：依赖 `crate::executor`（登记查询）、`rumi_core::protocol`；仅被父模块 `commands.rs` 的 `Command::Executor` 分支调用。

### `src/client/tui/task_followup.rs`（671 行）
- 读取深度：全文读取（1–671 行，分 1–340、341–671 两段）。
- 职责：任务详情页底部的追问输入行：常驻一行占位、按 `i`/回车聚焦，编辑口径与对话页一致；卡在跑时直接投递 `continue_task`（agent followup push），卡没跑时攒住追问、3 秒静默窗口后合成一次「带输入重启」，不新建卡。
- 关键类型/函数/常量：`MIN_ROWS=4`（L23）、`MIN_BODY=4`（L25）、`RESTART_DEBOUNCE_MS=3_000`（L27）；`Draft{task_id,text,cursor,focused}`（L30，换卡即作废）、`Restart{task_id,lines,due_ms}`（L39）；布局：`reserve`（L48，正文优先切底栏）、`input_rows`（L66）、`band_rows`（L77）、`Rows`/`rows`（L84/L93，空行→上线→输入→下线→控件）、`prompt_width`（L112）、`paint_band`（L119，提示符挂正文左留白）；状态：`ensure`（L131，cron 预约行只读不建草稿）、`focus`/`focused`（L168/L177）；`key`（L185，Shift+Enter 换行、Enter 提交、Ctrl-U/W/K/A/E 行编辑、聚焦时吞上下键防换卡）、`paste`（L265，只收文本、换行归一）、`delete_word`（L284）、`draw`（L307，复用 composer 光标行）；投递：`restart_wait`（L339）、`flush_restart`（L348）、`submit`（L378，状态为 inflight/running/tool-wait/waiting 且有 job 时直投，否则 `buffer_restart`）、`buffer_restart`（L418，同卡连发合并）、`send_restart`（L452，发不出去把字还给输入框）、`clear_text`（L483）。测试（L491 起）覆盖编辑、粘贴、布局与窄列退化。
- 上下游：依赖 `composer`（折行/光标）、`attachments`（字符原语）、`paint`（留白）、`input`、`clipboard`、`cron`（预约判定）、`crate::task_ops::continue_message`/`card_command`；被 `frame`（光标切换）、`detail`/`tasks` 绘制与事件循环（键盘、定时器 `restart_wait`）调用。

### `src/client/tui/dictionary.rs`（570 行）
- 读取深度：全文读取（1–570 行，分 1–300、301–570 两段）。
- 职责：TUI 侧词条库与笔记篇名索引：从 `notes/R-<词条>.md`（frontmatter `entry: true`）与旧表格 `R-dictionary.md` 双来源建典（篇优先），另建全量 `.md` 篇名索引供 `#` 补全与笔记整名链接；按目录签名缓存、秒级节流。
- 关键类型/函数/常量：`DICTIONARY_FILE="R-dictionary.md"`（L30）、`SCAN_INTERVAL=1s`（L32）、`HASH_PREFIXES=["R-","P-","A-"]`（L58，只补全不入典）；`Completion{name,hint,mtime}`（L41）、`NoteName`（L50）、`Dictionary`（L61，含 glossary/table/notes/note_names 四份缓存）；`fingerprint`（L81，正文缓存失效判据）、`entry_completions`（L88）、`note_completions`（L106）、`lookup`（L135）、`note_named`（L145，反引号整名命中）、`note_at`（L160，正文任意位置最长整名匹配、词边界）、`match_at`（L186，委托 GlossaryIndex）；`refresh_from_data_dir`（L192）→`refresh_table`（L222）/`refresh_notes`（L239）/`refresh_note_names`（L256，只给补全前缀篇读 hint）→`rebuild`（L285）；`scan_entry_files`（L296）、`scan_note_files`（L316）、`note_file_name`（L336）。测试（L345 起）用钉死 mtime（`BASE_SECS=1_700_000_000`，L352）验证缓存失效、hint 取 summary 首分句、P-/A- 不入典、最长优先。
- 上下游：依赖 `crate::presentation::glossary`（解析与匹配核心：`entry_from_note`/`parse_entries`/`GlossaryIndex` 等）；被 `frame::draw` 每帧 refresh，`completion`（# 补全排序）、`transcript`/`term_links`（词条高亮与链接）、任务/笔记详情（`note_at`）使用。

### `src/client/tui/paint.rs`（552 行）
- 读取深度：全文读取（1–552 行，分 1–280、281–552 两段）。
- 职责：各部位共用的对齐、折行、裁切原语：详情正文留白收缩、滚动条渲染、按显示宽度折行（ASCII 整词不拆、悬挂缩进、可携带链接标记）、右对齐与截断。
- 关键类型/函数/常量：`PROMPT="❯ "`（L10）、`SCROLLBAR_RESERVE=2`（L12）、`SCROLLBAR_COLS=1`（L14）、`DETAIL_PAD_LEFT=10`（L16）、`DETAIL_PAD_RIGHT=9`（L18）、`DETAIL_MIN_CONTENT=20`（L20）、`NOTES_CHAT_PAD_LEFT=3`（L22）、`NOTES_CHAT_PAD_RIGHT=3`（L24）、`NOTES_CHAT_SCROLLBAR_RESERVE=4`（L26，=3+1）、`SUGGEST_MAX_WIDTH=72`（L28）；`detail_inner`（L36）/`detail_inner_with_pads`（L40，窄终端先减右再减左、保底 20 列、更窄退化只留滚动条 1 列不 panic）；`scrollbar`（L61，超视口才画）、`scrollbar_always`（L82，恒画、拇指变色）、`render_scrollbar`（L108）；`wrap_spans`（L137）、`wrap_spans_hanging`（L141）、`LinkedRow<T>`（L199）与 `wrap_spans_links_hanging`（L206，折行同步携带链接）；`trailing_word_start`（L302）、`word_break_at`（L320，整词搬下一行）；`span_width`（L332）、`pad_spans`（L339）、`push_side`（L346）、`align_right`（L359）、`fit`（L373，超宽加 …）、`clip_spans`（L391）。测试（L410 起）覆盖整词折行、全宽度扫描留白。
- 上下游：依赖 ratatui、unicode-width、`crate::client::theme::Palette`；被 `frame`/`detail`/`transcript`/`composer`/`suggest`/`status`/`progress`/`task_followup` 等几乎所有绘制模块共用。

### `src/client/tui/frame.rs`（422 行）
- 读取深度：全文读取（1–422 行）。
- 职责：整帧拼装：上对话正文＋下通栏底栏（输入框＋提示行），按页别（Current/Tasks/Notes）决定布局；把 transcript 折行窗口渲染成 Paragraph，并把可点标记（ask/reply/name/notice/link）换算成屏幕坐标；维护鼠标选择高亮与选中文本提取。
- 关键类型/函数/常量：`draw`（L13，主入口：清光标→dictionary refresh→`tasks::layout` 分派→底栏→`progress::draw_hint`→抽屉→mull 词云→追问聚焦时切换终端光标）；`draw_chat_body`（L68，底部留 pool 状态行）；`draw_detail_chat`（L83，笔记详情＋对话双栏，左留 3 列）；`draw_panel`（L133，核心：`transcript::layout` 折行→follow/scroll 窗口→五类 marks 坐标换算→selectable_lines→选择高亮→滚动条）；`in_transcript`（L246）、`selected_text`（L252，跨行按列切片）、`slice_by_columns`（L285）、`highlight_selection`（L302，accent 底色或 REVERSED）；`footer`（L363，非 current 页只一行提示）、`composer_lead`（L382）、`composer_bar`（L391，补全列表＋分隔线/确认横幅＋composer 行）。
- 上下游：依赖 `paint`/`composer`/`status`/`suggest`/`tasks`/`transcript`/`term_links`/`progress`/`mull`/`task_followup`/`dictionary`；被 `terminal::RawTerm::draw` 每帧调用；`highlight_selection` 亦被 `detail::Shell::paint` 复用。

### `src/client/tui/progress.rs`（443 行）
- 读取深度：全文读取（1–443 行）。
- 职责：任务进度与 transcript 的汇合：判定哪些 LLM 气泡该从对话流里静默（归任务卡管理），提供每帧一次的任务查表索引；底部 pool 状态行；另含一套当前被 `PROGRESS_PANEL_ENABLED=false` 关闭的「进展抽屉」面板（点击/键盘/绘制代码保留）。
- 关键类型/函数/常量：`PROGRESS_PANEL_ENABLED=false`（L14，总开关）；`State{submission,jobs,hits,pending_hit,selected,scroll,max_scroll}`（L17）；`TaskIndex<'a>`（L38，`by_job` 键=(scope,peer,job 标识)、`by_id` 卡号、`chat` lane 判定；`new` L48、`task_of` L87、`card` L95、`chat_live` L107）替代逐气泡线性扫任务表；`quiet`（L119，managed 且非聊天 lane 且 phase 为 Thinking/Note/Streaming/Replace 时折叠）；`label`（L142，状态中文映射：完成/阻塞/暂停/未执行/排队中/异常/执行中 Ns）；`enabled`（L162）、`status_task`（L171）、`draw_status`（L190，画 `activity::pool_line`）、`draw_hint`（L217）、`open`/`click`/`key`（L248/L252/L282，面板开关关闭时短路）、`draw_drawer`（L324，任务步骤＋结论抽屉，占屏高 1/3，用 `ledger::step_summary` 整理步骤行）。
- 上下游：依赖 `activity`（提交与 pool 行）、`tasks`、`paint`、`status`、`term_links`、`crate::ledger::step_summary`、rumi-core 协议（Phase/Task/StepStatus）；被 `frame`（状态行/提示行/抽屉）、`transcript`（quiet 折叠与任务归属）、事件循环（点击/按键）调用。

### `src/client/tui/jobs_queue.rs`（408 行）
- 读取深度：全文读取（1–408 行）。
- 职责：本地执行队列的纯逻辑：取消、清空、断线挂起与重放标记（reissue）、重试挑选、cron 排队超时跳过、前台/侧线准入决策，以及断线重连后的提示与「等价重新申请」消息构造。
- 关键类型/函数/常量：`stop_job`（L5）、`cancel_queued`（L11）、`drop_cleared_work`（L18，/clear 连带取消 inflight/side/backgrounds/queue/voices 中命中会话的非任务工作）、`reject_queue`（L59，/stop 清队列并回 Phase::Error STOPPED）；`park_job`（L73）、`suspend`（L85，断线把在跑的放回队首并全部 `mark_reissue` L105 清 job_id）、`retain_replayable`（L110，只保留自己发起的非任务非对话）、`next_retry`（L115，reissue 队首挡路时不启动）；`tracked`（L133）、`absorb_followup`（L150，hub 追问只认本进程承载的 job，转 `agent::followup::push`）；`enqueue`（L167，记 queued_ms）、`skip_stale_cron`（L178，cron 卡等待超 grace 回 `QUEUE_SKIPPED` 终态）；`enum Admit{Start,Side,Queue,Skip}`（L211）与 `admit`（L218）；`take_foreground`（L234）、`fill_side`（L239）；`reconnect_toast`（L275）、`Pump`（L288）、`note_retry_fail`/`note_pump`（L293/L312，重试失败写 Sys 气泡）；`reissue_msg`（L342，asker 必须是本人；任务/对话不自动重放；按 scope/rumi/voice/images 还原 Say/Ask/Dm）。
- 上下游：依赖 `state`（Inflight/JobReq）、`jobs_run::start_side`、`agent::followup`、rumi-core 协议；被 TUI 事件循环（net_apply、/stop、/clear、断线处理）调用，与 `jobs_run.rs` 配对构成队列→执行链。

### `src/client/tui/outbound.rs`（359 行）
- 读取深度：全文读取（1–359 行）。
- 职责：出站消息的来源校验：消息体按声明渠道（用户输入/笔记引用/提及改写/图片附言）逐段拼装成清单，发送前与重放前都必须逐段与发送意图一致、wire 等于清单拼接；不符时按渠道＋步骤出回执，不发送、不改写，原文退回输入框。不解析正文措辞——用户原文里 marker 样字句仍归用户段。
- 关键类型/函数/常量：渠道常量 `CH_INPUT="用户输入"`（L11）、`CH_NOTE="笔记引用"`（L12）、`CH_MENTION="提及改写"`（L13）、`CH_IMAGE="图片附言"`（L14）；`Segment{channel,step,content}`（L18）、`Payload{wire,segments}`（L26）及 `from_segments`（L32）、`check`（L39，逐段比对＋拼接核对，回执含 40 字符片段）；`Intent{text,runner,note,mention}`（L81）；`say_segments`（L89，顺序：提及改写→笔记引用【笔记引用】note:X 包装→原文直传）、`compose_say`（L125）、`ask_segments`（L130，空文本用 `IMAGE_ONLY_REQUEST` 附言）；`wire_receipt`（L156，定位首个分歧、超出清单归「清单外追加」）；`notice`（L183，Sys 气泡回执）、`reject`（L204）、`replay_check`（L218，重放帧须仍等于清单且正文出自留存原文，提及切片用 mention 边界核对）。测试（L247 起）覆盖篡改指认、marker 样原文不误判。
- 上下游：依赖 `crate::client::mention`、`crate::prompts::runtime::IMAGE_ONLY_REQUEST`、`state::PendingSend`、`commands::restore_draft`；被 `commands`（queue_chat/replay）、attachments 图片发送路径使用。

### `src/client/tui/composer.rs`（279 行）
- 读取深度：全文读取（1–279 行）。
- 职责：输入行的渲染：光标块、占位文案、补全 ghost 后缀、多行折行（向上撑开、超上限跟光标滚）；对话页与详情追问行共用同一份折行/光标实现，并把光标位置记入 thread-local 供终端光标定位。
- 关键类型/函数/常量：`INPUT_MAX_ROWS=6`（L10）；`LAST_CURSOR` thread-local（L14）；`cursor_offset`（L18）、`followup_cursor_offset`（L24）；占位常量 `FOLLOWUP_HOLD="这张卡不能追问 · 换一张卡"`（L34）、`FOLLOWUP_FOCUSED_HOLD="回车提交追问 · Esc 退出输入"`（L36）；`lines`（L38，输入行＋图片标签行）、`input_lines`（L61，未起名占位 `/name`，经 `attachments::display` 换图片标签）；`followup_lines`（L77）、`followup_rows`（L96）、`followup_idle`（L112，未聚焦 dim 预览＋「i 继续」）、`followup_hold`（L125）；核心 `draw_lines`（L133，唯一折行实现：宽字符计宽、换行、光标块、ghost、超 6 行滚动窗口、首行 `❯`/续行 `↑` 标记）；`ghost_suffix`（L257，补全选中项未打完的后缀）。
- 上下游：依赖 `paint::PROMPT`、`attachments`（显示映射）、`selected`（补全选中）；被 `frame`（composer_bar/光标）、`task_followup`（draw/input_rows）调用。

### `src/client/tui/state.rs`（273 行）
- 读取深度：全文读取（1–273 行）。
- 职责：TUI 全部共享状态定义：气泡、待确认发送帧、在跑任务句柄、事件枚举 Note，以及聚合根 `UiState`（连接、输入、任务页、绘制标记、词典、hub 候选链等）；另提供单测空状态与行内链接环境开关。
- 关键类型/函数/常量：`enum Kind{Human,Llm,Sys}`（L6）；`Bubble`（L13，含 tag 机器标记：空/`executor`/`dispatch`，及 task_id 卡号）；`PendingSend`（L30，留存原文＋来源清单 segments＋mention 边界，供重放校验）；`Inflight`（L42，cancel watch、JobReq、gen、共享 RunLog）；`enum Note`（L50，事件：Key/TermOpen/Clipboard/Boot/Srv/Down/JobIdle/SideIdle/VoiceIdle/Update/Notes）；`UiState`（L64，约 70 字段：name/session、pending_send/chat_epoch、conn_error 常驻断线原因、hub_chain/hub_connected_index/hub_explicit/hub_switch/hub_peek、limits 本机执行位快照、五类点击 marks、selection、dictionary/mull/tasks/term_links/progress/transcript_cache 子状态、exit_confirm 空闲 Ctrl-C 待确认）；`bare(name)`（L158，#[cfg(test)] 空状态不读盘）；命中结构 `AskHit/ReplyHit/NameHit/NoticeHit/LinkHit`（L228/L235/L242/L249/L258）；`note_inline_links()`（L268，`RUMI_NOTE_INLINE_LINKS=0/false/off` 关闭，默认开）。
- 上下游：依赖 rumi-core 协议、`crate::client::device`（HubCandidate/Device）、`crate::limits`、theme、各子模块 State；被本组所有模块及整个 tui 引用，是事实上的中枢数据结构。

### `src/client/tui/status.rs`（256 行）
- 读取深度：全文读取（1–256 行）。
- 职责：底栏提示行：按页别与状态（toast、待决卡数、排队条目、连接中/未连上、补全/图片持有、删除二次确认）拼快捷键提示；另含暂未启用的在线人数行。
- 关键类型/函数/常量：`pending_tasks`（L12，房间卡待确认迭代器）；`selected_toggle_label`（L18，␣ 键语义：暂停/继续/重启/启动/不可用）；`online`（L33，#[allow(dead_code)] 在线行未画）；`hint`（L43，核心分支：有 toast 时附「待决 N」g 快捷键；detail_chat 补全/图片/常规键位；tasks 页导航＋␣ toggle＋事件面板 v 回详情＋alt 全键位；未起名 /name；末尾恒有 Ctrl+R 词云）；`shortcuts`（L175，按列宽贪心拼接「键 描述 · …」，dd 删除确认时第二个 d 高亮）。测试（L243 起）钉住房间提示文案。
- 上下游：依赖 `paint::{align_right,fit}`、`tasks`/`task_view`（页别与动作）、`hits`（补全）、`agents::online_label`；被 `frame::footer`、`progress::draw_hint`、`progress::draw_drawer`（抽屉底部键位）调用。

### `src/client/tui/jobs_run.rs`（259 行）
- 读取深度：全文读取（1–259 行）。
- 职责：共享执行引擎的 TUI 生命周期适配：把队列里的 JobReq 起跑成 tokio 任务（主槽/侧线/后台/语音四种），补 TUI 执行身份，泵队列填槽，并汇总本进程攥着的 job id 供心跳防误判失联。
- 关键类型/函数/常量：`RunnerLoc{bin,cwd}`（L5）；`background_count`（L10）、`background_room`（L18，上限来自配置生效值非常量）；`pump_backgrounds`（L22，限额内从队列取非前台非 reissue 起跑）、`pump_job`（L50，先处理 reissue 队首→`reissue_msg` 重发，否则 `next_retry` 起跑，返回 `Pump`）；`attach_tui_identity`（L110，补 execution_device=stable_device、execution_role="tui"）；`start_job`（L124，rumi 走 `run_rumi`、否则 `run_plain`，完成发 `Note::JobIdle`）、`start_side`（L169，共享前段 RunLog，发 SideIdle）、`start_voice`（L197，发 VoiceIdle）、`voice_job_key`（L219）；`JOB_HEARTBEAT_ACTION="job_heartbeat"`（L223）；`held_job_ids`（L228，去重汇总 queue/inflight/side/backgrounds/voices 的 job id——hub 180s 无进度判失联，本地每 30s 心跳保排队 job）。
- 上下游：依赖 `crate::client::execution`（JobReq/run_rumi/run_plain）、`crate::client::device::stable_device`、`jobs_queue`（next_retry/reissue_msg/Pump）、`state`（Inflight/Note）；被 TUI 事件循环（重连后泵、空闲泵、心跳定时器）调用。

### `src/client/tui/reconnect.rs`（244 行）
- 读取深度：全文读取（1–244 行）。
- 职责：连接生命周期：按 hub 候选链拨号与握手（Join→McpConfig）、指数退避重连调度（超过上限收口不再重连）、连接读写循环 net_loop（坏帧可跳过、DevicePing 即回 Pong）。
- 关键类型/函数/常量：`type Conn`（L7，读写半连接＋欢迎 ServerMsg）；`spawn_boot`（L13）；`reset_fail_streak`（L28，连上 ≥`RECONNECT_STABLE`=8s（定义于 mod.rs L66）才清零失败数）、`backoff_ms`（L32，200ms×2^(fails-1)，shift 封顶 5 即最大 6400ms）、`reconnect_toast`（L38，fails≤`RECONNECT_MAX`=6（mod.rs L65）才继续）、`gave_up_toast`（L42）；`schedule_reconnect`（L46，代际 AtomicU64 防旧重连任务抢连；放弃时 `restore_pending_sends`）；`dial_chain`（L92，逐候选试，仅瞬态失败推进下一跳，hub 明确拒绝立即终止；每轮从链首起，主 hub 恢复自然回切）、`chain_error`（L129，单候选保留旧文案，多候选串每跳原因）、`dial`（L143，ensure_hub→TCP→tune_socket→join_reply→McpConfig）；`net_loop`（L182，pin 住 read future 保证取消安全，biased select 优先出站）、`read_why`（L234，io 错误中文化）。
- 上下游：依赖 `crate::client::device`（HubCandidate/stable_device/prepare_mcp_config）、`crate::client::handshake`（JoinFail/join_reply）、rumi-core tcp/帧编解码、`commands::restore_pending_sends`；被事件循环（Boot/Down 事件、/reconnect）调用，产出 `Note::Boot/Srv/Down`。

### `src/client/tui/detail.rs`（233 行）
- 读取深度：全文读取（1–233 行）。
- 职责：Cron/Notes/Tasks 三页共用的详情页外壳：Clear＋不滚动头部＋滚动正文＋底部留白＋可选 1 行 footer；统一折行、滚动条长度口径（正文总行数含留白）、点击命中行换算与翻页键。
- 关键类型/函数/常量：`Shell{area,body,footer}`（L20）与 `open`（L45，`[Min(0),Length(1)]` 切 footer，套 `paint::detail_inner`）、`paint`（L65，折行→`row_of` 行号映射→补 `DETAIL_BOTTOM_PAD`=5 行留白（mod.rs L64）→reveal 行保证露出→写 selectable_lines/transcript_origin→选择高亮→滚动条，返回 `Painted`）；`Painted{body,start,row_of,content_length,max_scroll}`（L30）；`empty`（L152，空态清选择）、`section_header`（L163，加粗 mist）、`footer_controls`（L173，`  [名字]` 控件依次排、放不下整条丢、命中区进 `tasks.hits`）、`rule`（L209，分隔线宽度由调用方定）、`scroll_key`（L223，PgUp/PgDn 步长=视口-2 至少 1，Home/End 直达）。
- 上下游：依赖 `paint`、`frame::highlight_selection`、`tasks::Action`、theme；被 `tasks`（任务详情）、`notes`（笔记阅读）、`cron`（预约详情）三页绘制与按键处理调用。

### `src/client/tui/terminal.rs`（234 行）
- 读取深度：全文读取（1–234 行；含 main@94d8963d 的 draw 借用修复，修复后全文重读核对）。
- 职责：终端进入/恢复与每帧输出的底座：raw mode、备用屏、键盘增强（iTerm2 特判）、鼠标捕获、括号粘贴的模式管理（Drop 兜底恢复）；每帧画完后用 OSC 8 给链接区域补超链接，并把隐藏光标移回输入位置以稳住输入法候选框。
- 关键类型/函数/常量：`mouse_enabled()`（L17，`RUMI_NO_MOUSE=1` 时全部鼠标事件留给模拟器）；`command_down()`（L21，macOS 非 SSH 时经 CoreGraphics `CGEventSourceFlagsState` 查 Cmd 按下，SGR 鼠标报不带 Cmd）；`RawTerm{terminal,iterm_key_releases,links,_modes}`（L37）、`enter`（L139）、`draw`（L168，先取 Copy 的 `completed.area` 解除缓冲借用冲突（94d8963d 修复），diff 后重发上一帧链接区域清除旧 OSC 8、`term_links::screen_links` 新链接、光标回输入位）；`keyboard_flags`（L44）、`iterm_key_releases`（L55，仅本地 iTerm.app 且键盘增强开）；`TerminalModes`（L66，六项模式布尔，`enter` L76/`restore` L99 逐项恢复取首错，`Drop` L125 兜底）；`link_cells`（L203，宽字符左边界对齐取格子）、`emit_links`（L221，SavePosition→OSC 8 开/关包着重画→RestorePosition）。
- 上下游：依赖 crossterm/ratatui、`frame::draw`、`term_links::screen_links`；被 TUI 主循环持有（唯一的终端句柄），键盘增强判定影响事件循环的按键处理。

### `src/client/tui/attachments.rs`（195 行）
- 读取深度：全文读取（1–195 行）。
- 职责：输入框里图片路径的「标签化」：识别指向图片文件的路径 token（含引号、反斜杠转义、Finder 粘贴的带空格路径），显示为 `[📷 文件名]`，并提供光标在原始文本与显示文本间的映射、按标签整体移动/删除的原语。
- 关键类型/函数/常量：`Tag{range,label}`（L6）；`label`（L11，扩展名白名单 png/jpg/jpeg/gif/webp/bmp/tif/tiff/heic/avif，排除 URL 与换行）；`reference_start`（L26，`/ ~/ ./ ../` 开头判定）；`tags`（L36，核心扫描：引号/转义处理＋无引号带空格路径的逐词试探）；`starts_with_image`（L123，首 token 即图片——`/` 开头文本不当命令的判据）、`starts_with_image_path`（L127）；`snap_cursor`（L131）、`display`（L138，原文→显示文本＋光标映射）、`step`（L161，左右移动整标签跳过）、`erase`（L180）、`expand`（L187，删除范围扩到整标签）。
- 上下游：依赖 `input::byte_at`（字符↔字节换算）；被 `composer`（显示）、`commands`（`/` 命令与图片路径区分）、`task_followup`（编辑原语）、事件循环（光标/删除、图片发送识别）使用。

### `src/client/tui/suggest.rs`（145 行）
- 读取深度：全文读取（1–145 行）。
- 职责：补全菜单的渲染（候选由上层 completion 决定）：最多显示 5 条、选中高亮、@提及查询子串反显、# 词条限宽、设备目标展开为「agent · 设备 · 席位 · roles」、命令补全带分页指示。
- 关键类型/函数/常量：`lines`（L10，窗口起点=comp_i-4 收敛、`SUGGEST_MAX_WIDTH=72` 限 # 槽、命令槽超 5 条加「命令 i/N · ↑↓ 浏览」行）；`device_target_label`（L84，`owner/device/agent` 三段目标查 `ui.devices` 补席位信息）；`aligned_hit`（L111，show 列对齐＋2 空格接 hint）；`mention_spans`（L119，忽略大小写找查询子串、REVERSED 反显、`clip_spans` 裁切）。
- 上下游：依赖 `paint`（PROMPT/fit/clip_spans/SUGGEST_MAX_WIDTH）、`hits`/`slot`（候选与当前槽）、rumi-core 设备目标协议；被 `frame::composer_bar`/`composer_lead` 调用。

### `src/client/tui/agents.rs`（97 行）
- 读取深度：全文读取（1–97 行）。
- 职责：本机名与在线席位的文案辅助：取本机机器名并清洗为合法昵称、列出已配置执行器、生成在线人数与席位详情提示（部署版本/sha/更新状态）。
- 关键类型/函数/常量：`machine_name`（L5，`scutil --get ComputerName`→`hostname -s`→"rumi" 回退）；`cmd_trim`（L12，子进程输出 trim）；`sanitize_name`（L26，去空白与 `/`、截 24 字符，不合法回退 "local"）；`configured_executors`（L39，`executor::list_active_names`）；`online_label`（L45，dead_code：设备数>昵称数时按「N 端在线」）；`presence_hint`（L53，席位的 presence_label＋roles＋deployment.summary/sha＋更新状态/失败，自己加「自己 ·」前缀）。
- 上下游：依赖 `crate::executor`、`crate::client::device::presence_label`、`valid_name`；被启动流程（默认名）、`status::online`、@提及补全与席位提示使用。

### `src/client/tui/mentions.rs`（53 行）
- 读取深度：全文读取（1–53 行）。
- 职责：@提及的语义路由：把自由文本里的 `@rumi`/`@执行器`/`@名单` 解析成路由决策（发给 rumi、发给执行器、或用法错误），并提供候选执行器名单与最长名字优先的提及定位。
- 关键类型/函数/常量：`enum AgentRoute{Executor(String),Rumi,Bad(String)}`（L5）；`agent_route`（L11，`@名单` 群发须带正文→Rumi；`@rumi` 空正文报用法；含 `/` 的设备目标拒绝「须使用执行器名」；命中执行器且正文非空→Executor）；`executor_names`（L37，`ui.agents` 过滤 valid_runner 非 rumi、排序去重、RUMI 置顶）；`find_mention`（L48，名单加兼容名 "llm"、按名字长度降序交给 `locate_mention` 最长优先）。
- 上下游：依赖 `crate::client::mention`（locate_mention/mention_body/room_mention_group）、rumi-core 协议校验；被 `commands::handle_cmd`/`send_chat`、outbound（提及段）、补全使用。

### `src/client/tui/clipboard.rs`（47 行）
- 读取深度：全文读取（1–47 行）。
- 职责：系统剪贴板读取：优先取图片（RGBA 原始像素校验后编码 PNG 转协议 Image），无图片则取文本；错误统一为中文文案字符串。
- 关键类型/函数/常量：`enum Content{Image(Image),Text(String)}`（L5）；`read()`（L10，arboard `get_image`→`ContentNotAvailable` 回退 `get_text`）；`encode_image`（L22，宽高非零、字节数=宽×高×4 校验，png::Encoder RGBA8 编码后 `Image::from_png`）。
- 上下游：依赖 arboard、png、`rumi_core::protocol::Image`；被事件循环粘贴处理（`Note::Clipboard`）消费，结果进对话页 `ui.images` 或 `task_followup::paste`（追问拒图）。

## 本组要点 · 09e（供主文档）

- **斜杠命令分发**：`commands.rs` 用注册表 `COMMANDS`（含中文别名）解析 10 个命令；未知 `/xxx` 在未起名时视为起名请求，图片路径开头（`attachments::starts_with_image`）不当命令；自由文本不经关键词推断，走 `mentions::agent_route` 的 @提及结构化路由，默认发给 rumi。停止请求三来源（Esc/Ctrl-C//stop）统一 `request_stop`：优先停活动提交→任务页选中可停卡→本地 inflight；提交未分配时挂 pending stop 等 job id 到位再发。
- **出站防注入**：`outbound.rs` 是发送链的关卡——消息体必须等于「渠道＋步骤」来源清单的拼接，且清单等于提交时的意图；重连重放仅同 chat_epoch、同 owner、30 秒内且过 `replay_check` 的留存帧才重发，任何不符都出中文回执、原文退回输入框，不静默改写。
- **绘制管线**：`terminal::RawTerm::draw`（模式管理＋OSC 8 链接＋输入法光标回位）→ `frame::draw`（整帧拼装：tasks::layout 分派页面、transcript 折行窗口、五类点击 marks 坐标、选择高亮、通栏底栏）→ `paint.rs` 共用原语（详情留白 10/9＋滚动条 1 列、保底 20 列逐级退化；ASCII 整词折行；链接随行折行）。详情页三页共用 `detail::Shell`（头部不滚＋正文滚＋5 行底留白＋footer 控件）。`composer::draw_lines` 是对话输入与追问行唯一的光标/折行实现（最多 6 行向上撑开）。
- **队列与执行面板**：`jobs_queue`（纯队列逻辑：reissue 断线重放标记、cron 排队超 grace 跳过、admit 前台/侧线/排队决策）＋ `jobs_run`（起跑适配：主槽/侧线/后台/语音，TUI 身份注入，held_job_ids 每 30s 心跳防 hub 180s 失联误杀）。`progress.rs` 用 TaskIndex 把任务归属从线性扫改成查表，quiet 折叠任务管理的中间气泡；进展抽屉面板整体被 `PROGRESS_PANEL_ENABLED=false` 关闭但代码保留。
- **追问与重连**：`task_followup` 卡在跑直投 `continue_task`，没跑则 3 秒 debounce 合并成一次带输入重启，不新建卡；`reconnect` 按候选链拨号（仅瞬态失败降级、明确拒绝即停），200ms 起指数退避、6 次收口、连稳 8s 清零，重连成功后 pending_send 校验重放＋队列 reissue 泵回。
- **状态栏与辅助**：`status::hint` 按页别/连接态/待决数拼快捷键（g 待决、␣ 暂停继续、Ctrl+R 词云恒在），断线原因 `conn_error` 常驻底栏不只靠 toast；`dictionary` 双来源词条＋全量篇名索引（1s 节流、签名缓存、fingerprint 驱动正文缓存失效）；`suggest` 渲染 ≤5 条补全；`agents`/`clipboard`/`attachments` 提供机器名、剪贴板图片、图片路径标签等小能力。
