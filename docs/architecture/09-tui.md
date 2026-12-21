# 09 · TUI 客户端

本册覆盖 `src/client/tui/` 全部 31 个文件：主循环与输入、聊天转录、笔记/任务/cron 详情与阅读视图、终端链接、绘制管线、命令分发与重连。TUI 只渲染与发命令，本地不做任务状态机。

> **对账状态（task 1a2843f6fee-1f0）**：本册已全量对账到当前代码。`StepStatus::NoChange` 在任务页与详情行视同已了结步骤参与分组/筛选，渲染标记「≠」（control.rs）/摘要「 · 无需改动」（step_summary.rs），与 Skipped 同列。旧验收/确认作答链路（`TaskAnswer`/`TaskConfirmation`/词条抽屉/待决选项）已随确认机制移除，相关活跃描述已删除或改为移除注记；`term_links.rs` 已重写为外部链接模块。

## 本组要点 · 09a（供主文档）

- **任务面板是纯投影，不做状态机。** 任务列表、状态、排队号全部来自 Hub 推送（`ServerMsg::Tasks`/`TasksPacked` 压缩包），本地 `State` 只存选中、筛选、栏模式、草稿与渲染缓存；删除/暂停等操作发出后不本地改状态，等 Hub 回推快照（有测试 `delete_waits_for_the_hubs_task_list` 钉住此口径）。操作合法性只做前置提示（`ledger::control::check`、`task_view::toggle_action`），权威判定在 Hub。
- **出站 ClientMsg**：`TaskControl`（暂停/继续/删除等，L2723）、`TaskReassign`（L1160）、`TaskDetail`（按需补已结束卡全量，L352）、`DeletedTasks`（翻到「最近删除」档才拉，L3114）、`ExecutorActionConfirm`（执行器动作确认，L1356）、`Tasks`/`TasksPacked`（经 `net_apply::tasks_request` 主动刷新，L1429）。旧 `TaskAnswer`/`TaskAnswerWithdraw` 已随确认机制移除。
- **入站 ServerMsg**（经 `net_apply.rs` 回放）：`Tasks`/`TasksPacked` → `sync`；`DeletedTasks` → `set_deleted`；`TaskDetail` → `apply_detail`；`Crons` → `sync_crons`。旧 `TaskAnswerReceipt`/`TaskAnswerWithdrawReceipt` 回放已移除。
- **执行结束与任务结案分离**：UI 文案层明确「已提交/执行结束」不代表任务结案；旧回答草稿 15 秒回执等待（`ANSWER_WAIT_MS`）机制已随确认作答链路移除。
- **两个例外走本地**：事件只读面板直接读本机账本（`ledger::task::projected` + 侧车归档拼回），注释明确「不进协议也不进 rumi_task」；笔记读本地盘，笔记↔任务关联写盘后再发任务快照请求同步。断线空态文案区分「没数据」与「没连上 hub」。

---

本组深读 `src/client/tui/` 下三个渲染/交互模块：`transcript.rs` 把气泡布局成可滚动、可点击的对话转录；`term_links.rs` 负责外部链接的安全打开与屏幕链接收集（旧待决词条/说明抽屉已随确认链路删除）；`notes.rs` 提供笔记列表与只读详情，并把正文词条、相关任务登记成可点命中。三者都只消费 `UiState` 快照做呈现与命中登记，真正的执行/写盘统一走 Hub 的 `ClientMsg` 或 `task_ops`，不在 TUI 里另造状态机。行号与常量数值均按当前 worktree 实测（`wc -l`：2951 / 193 / 1636）。

### `src/client/tui/transcript.rs`（3063 行）

- **读取深度：全文读取（1–2951 行，分页读完）**，无未读段。
- **职责**：把 `UiState.bubbles` 布局成一屏对话转录——区分气泡（人/LLM 原话）、单行系统记录、按卡折叠的通知、待确认记录；用「段级缓存 + 行高前缀和 + 二分视口」避免每帧重排长历史；同时产出五类可点热区（@名字、↩引用、⚠报错转交、正文词条链接、通知展开）。
- **关键类型/函数/常量**（按功能块分组，函数标大致行号）：
  - **布局骨架与视口**：`Transcript`（47，`total` + `Vec<BlockRef>`）、`BlockRef`（53，段首全局行号 `start` + `Arc<Block>`）、`Block`（67，一段的行与五类热区）、`Window`（78，裁好的视口行 + 全局行号热区）、`Transcript::window`（91，`partition_point` 二分定位、只克隆视口内行段）。
  - **段缓存**：`Cache`/`CacheInner`（172/176，`RefCell` 包 map+LRU 序+行数预算+命中计数）、`Cache::body`/`hit`（201 起）、`Builder`（244，`push`/`put`/`blank`/`finish`）、`global_key`（300，调色板/名字/在线名单/词条库/已知卡集/链接开关混入签名）、`signature`（320）、`kind_tag`（312）。常量 **`CACHE_LIMIT = 8192`（41 行）**、**`CACHE_LINES = 100_000`（43 行）**（段数 + 行数双预算淘汰）。
  - **热区标记类型**：`AskMark`（327）、`ReplyMark`（335）、`NoticeMark`（343，带稳定 `key`）、`NameMark`（351）、`LinkMark`（360，携 `DictLink`）、`NameChip`（367）。常量 **`ASK = "⚠"`（373 行）**、**`REPLY = "↩"`（374 行）**。
  - **主布局入口**：`layout`（376，过滤可见/静默/过程气泡→按任务或连发分段→通知归组→待确认补录→空态）、`turn_details_key`（503）、`push_turn_details`（509，本轮工具详情折叠）、`record_key`（562）、`bubble_key`（574，参与渲染的每个量都入签名，停止标题取自任务快照单独计入）。
  - **分段与归类判据**：`task_topic`（611）、`same_turn`（618）、`is_record`（647）、`system_action`（654）、`presence_tail`（690）。常量 **`CLUSTER = 5 * 60 * 1000`（36 行，普通连发 5 分钟一段）**、**`AGENT_SEP = " · "`（37 行）**。
  - **通知折叠**：`notice_group`（703，先卡号→job 反查→自成一条）、`notice_key`（721）、`notice_cache_key`（729）、`is_notice`（748）、`relayed`（794）、`task_result`（815）、`notice_tag`（831）、`notice_card`（840）、`notice_title`（851）、`notice_body`（857）、`strip_mention`（863）、`notice_device`（871）、`notice_mark`（881，`←/↳/<</→`）、`notice_label`（892）、`followup_notice`（902，追问不接展开）、`notice_brief`（907）、`notice_row`/`notice_row_spans`（936/947）、`notice_mark_style`（961）、`notice_prefix_items`（969，记号＋前缀分段并支持带链接的 span）、`render_notice`（984，折叠一行/展开按时间追加；通知行不出现裸卡号，标题挂 `rumi-task` 标题链接，卡 `await_owner` 时加黄色加粗 `· 待拍板` 标；`notice_cache_key` 混入卡 `await_owner`/`title`/`status` 保证状态变化刷新缓存，`notice_is_terminal_or_anomaly` 对待拍板卡默认冒泡）。
  - **系统记录**：`render_record`（1122，`✓/X/?` 前缀）、`stop_record`（1165）、`insert_at_before_live`（1171，历史插在整段执行前）。
  - **气泡渲染**：`bubble_cap`（1185，本人 `cols*2/3`）、`peer_cap`（1190，他人 `cols*8/10`）、`render_bubble`（1194，右对齐/左对齐两套、连接线拐角、尾部图标）、`speech_settled`（1504，仅 Done/Error 出正文）、`link_glyph`（1508）、`peer_lead`（1520）。局部常量 **`GAP = 2`（1347 行）**；表头钟点预留 `reserve = 8`（render_bubble 内）。
  - **尾部图标与热区登记**：`ask_button`（1538）、`TailIcon`（1550）、`tail_icons`（1557）、`icons_that_fit`（1580）、`icon_span`/`icon_width`（1597/1601）、`note_icon`（1605）、`remember`/`remember_reply`/`remember_links`/`remember_names`（1622/1634/1647/1666）、`name_chips`（1684，`名字 · assistant` 拆两个热区）。
  - **引用与报错转交**：`ask_for`（1725）、`reply_quote`（1732，`> ↩ 名字：…`）、`quote_name`（1767）、`technical_error`（1781）、`handoff_text`（1798）、`error_excerpt`（1807，自首条错误行起取 12 行、约 600 字上限）、`error_line`（1831，error/panic/traceback/npm ERR 等特征）。
  - **正文折行与词条核验**：`speaker_color`（1853）、`paint_body`（1860，仅测试）、`paint_body_with_check`（1869，折行带走链接、`↩ ` 引用行灰化）、`MissingKind`（1912）、`RefCheck`（1916，已知卡集 + 卡/笔记存在性缓存，笔记缺失只灰化不加后缀）、`annotate_missing_refs`（1995，查无此卡标红）。
  - **加载行**：`working_line`（2033）、`readable_line`（2054）、`quiet_progress`（2119，去轮次/工具英文名）、`with_zhengzai`（2165）。常量 **`READABLE_WIDTH = 48`（2049 行，约 24 个汉字）**。
  - **测试**（约 2178–2951）：夹具常量 `CARD/TITLE/TEXT/TS`，覆盖私信回放、`/hub` 渲染、本轮详情折叠、cron/追问/自派单折叠、执行器动作确认点击只发 confirmation_id、缺失卡/笔记标记、待拍板通知的黄色标识与缓存刷新、已删卡链接保留可读标题且不出现裸卡号等。
- **上下游**：依赖 `super::paint`（fit/pad_spans/push_side/span_width/wrap_spans/PROMPT）、`super::progress::TaskIndex`、`super::activity`、`super::task_view`、`super::attachments`、`super::terminal`、`super::markdown`、`super::notes::link_cells`、`super::{visible,Bubble,Kind,UiState}`；`crate::client::theme::Palette`、`crate::presentation::links::{task_id_at,DictLink,LinkKind}`、`crate::ledger::phase_name`、`crate::task_ops`/`crate::data_dir`、`crate::agent::llm::one_line`、`rumi_core::protocol`。被 `frame.rs`（`transcript::layout`，158 行）驱动；缓存挂 `UiState.transcript_cache`（state.rs 152），展开态 `UiState.notice_open`（141）、行内链接开关 `UiState.note_links`（148）；热区经 frame/input 换算成屏幕命中。

### `src/client/tui/term_links.rs`（84 行）

- **读取深度：全文读取（1–84 行）**。
- **职责**：终端外部链接层——网址交给系统默认浏览器、本地命令在新终端窗口打开。旧版的待决词条/说明抽屉/二次确认作答机制（`Confirmation`/`TermKind`/`TermTarget`/`TermMark`/`TermHit`/`TermCard`/`DrawerPage`/`PendingList`/`State`、`FULLWIDTH_OPEN`/`OPTION_SEP`/`DRAWER_DEPTH`/`ACTIVE_QUESTIONS`/`CONFIRM_WAIT` 常量、`is_term_question`/`osc8_uri`/`banner_line`/`confirmation_*`/`append_cards`/`paint_card`/`wrap_terms`/`open_uri`/`activate`/`validate_target`/`submit_option`/`open_drawer`/`draw_pending_list`/`draw_drawer`/`key`/`cycle_focus` 等）已整体删除。
- **关键类型/函数/常量**：
  - **注入点**：`ExternalLinkOps`（L11，`open_command_in_terminal` 函数指针）、`EXTERNAL_LINK_OPS`（L15，便于测试替换）。
  - **外部打开**：`is_external_url`（L19，http/https/ws/wss）、`open_in_browser`（L28，笔记正文网址交系统浏览器）、`open_registered_link`（L39，拦截 http/https/rumi-note/rumi-task/javascript/data/file/vbscript 及带凭据/空 host）、`open_system_link`（L53，拒控制字符）、`open_system_link_platform`（L61 Windows ShellExecuteW / L84 macOS `open`、其余 `xdg-open`）、`open_task_external`/`_with`（L100/L104，外部 URL 提示 Cmd/Ctrl+点击、本地命令走新终端）、`spawn_command`（L126，Linux/Windows）、`open_command_new_terminal`（L140 macOS osascript 等 Apple event 结果 / L165 Linux 候选终端 / L181 Windows cmd / L188 其他不支持）。
  - **屏幕链接**：恒空的 `screen_links` 收集已随 OSC 8 下发链删除。
- **上下游**：依赖 `url::Url`、`std::process::Command`、`windows_sys`（Windows）。被 `tasks.rs`（`open_task_external`/`open_in_browser`/`open_registered_link`）调用。旧 `UiState.term_links` 状态字段已移除。

### `src/client/tui/notes.rs`（819 行）

- **读取深度：全文读取（1–1636 行，分页读完）**，无未读段。
- **职责**：Mulling/Tasks 页的笔记段——列表（日期分类 + 二级域词 + 全文搜索）与只读详情渲染；按秒节流扫目录、异步读正文并缓存；登记笔记↔任务外链；把正文词条、相关任务换算成可点命中。笔记内容本身只读，写入走 Hub 或 `task_ops`。
- **关键类型/函数/常量**（按功能块分组）：
  - **数据模型**：`Entry`（21，name/bytes/mtime/priority）、`Filter`（31：Active/Previous/Resources/Archive）、`Filter::label`（40，活跃/以前/规则/归档）、`State`（51，entries/selected/filter/group/query/searching/offset/list/total/bodies/remote/请求与内容缓存）。
  - **`State` 方法**（79 起）：`update_day`、`set_remote`（换源清缓存）、`selected_entry`、`has_search_bar`、`searching_scope`、`truncated`、`header_rows`（与 tasks.rs 左栏高度共用）、`visible`（搜索时忽略分类/域词全目录搜）、`ensure_bodies`/`ensure_bodies_in`/`ensure_bodies_remote`（按 mtime 增量建正文索引）、`matches_query`、`groups`（出现≥2 次的域词才立标签）、`prune_group`、`set_group`、`visible_entries`/`visible_len`、`tabs`、`set_filter`、`set_query`、`clear_search`、`reveal`（链接跳转不被分类/搜索挡住）、`replace_entries`、`reconcile_selected`。
  - **分类与搜索判据**：`same_note`（420，按 stem 比）、`group_key`（428，去前缀后的域词）、`group_matches`（447）、`note_group`（451，R-→规则、Archive-→归档、其余按本地日期今天/以前）、`search_matches`（470，忽略大小写、空格分词**任一命中**、文件名+正文）、`sort_entries`（483，复用 `note::order_notes`）。
  - **格式化**：`format_local`（492）、`format_list_time`（501）、`format_bytes`（510，字节/KB/MB）。
  - **刷新与异步加载**：常量 **`SCAN_INTERVAL = Duration::from_secs(1)`（522 行）**、`scan_due`（525）、`refresh`（532）、`apply_list`（546）、`Loaded`（562，List/Content 带请求 id）、`request_id`（570，原子自增）、`request_visible`（576，`spawn_blocking` 列目录/读正文）、`apply_loaded`（610，按请求 id 与源校验丢弃陈旧结果）、`refresh_now`（635，跳过节流）。
  - **笔记↔任务链接**：`linked_notes`（640）、`related_tasks`（647）、`note_label`（658）、`active_note`（667）、`selected_note_reference`（671）、`has_note_link`（687）、`link_note_to_task`（694，走 `task_ops::link_task` 写盘）、`attach_note_link`（711，写盘成功后本地记录同步，不等 Hub 回推）。
  - **列表绘制**：`cached_content`（726）、`draw_filters`（736）、`draw_scope_hint`（753）、`draw_truncated_hint`（768）、`draw_groups`（789）、`draw_search_bar`（816）、`draw_list`（849，头部行让位规则 + 选中滚动 + 每行登记 `Action::JumpNote` + 滚动条）。
  - **详情绘制与命中**：`draw_detail`（1019，frontmatter 链接区 + Markdown 正文 + 相关任务，换算 `Action::DictLink/JumpTask/JumpNote`）、`dict_link_label`（1196）、`linked_task_ids`（1208）、`link_task_id`（1216）、`recolor_links`（1227，已登记链接换金色）、`link_cells`（1247，折行后各段链接列区间，供 transcript/tasks 复用）、`fit_plain`（1262）。旧 `OptionRow`/`pending_options`（待决选项插行与 `Action::NoteAnswer` 命中）已随确认机制移除。
  - **测试**（约 1282–1636）：本地午夜分类迁移、链接打开旧笔记、换源丢弃陈旧结果、正文搜索（含真盘夹具）、OR 分词、头部行数、笔记+对话分栏留白与输入框通栏等。
- **上下游**：依赖 `super::paint`、`super::tasks::Action`、`super::detail`（Shell/empty/section_header）、`super::markdown::paint_markdown_with`、`super::UiState`；`crate::note_name::{prefix_badge,stem,PREFIX_SEP}`、`crate::presentation::links::{dict_link_from_frontmatter,DictLink,LinkKind}`、`crate::agent::tools::note`（notes_dir/read_note/read_note_for_ui/list_notes_for_ui/order_notes/note_links/NoteEntry）、`crate::ledger::{local_day,format_ts}`、`crate::task_ops::link_task`、`crate::log_err_here`、`rumi_core::protocol::{Task,TaskExternalLink}`。被 `tasks.rs`（refresh/refresh_now/draw_list/draw_detail/link_cells）与 `mod.rs`（`request_visible`/`apply_loaded`）调用；状态挂 `ui.tasks.notes`，异步结果经 `Note::Notes`（state.rs 61）回灌。

## 本组要点 · 09b（供主文档）

- **聊天转录渲染（transcript.rs）**：核心是「段级缓存 + 行高前缀和 + 二分视口」——`Cache` 以内容签名（正文/宽度/调色板/词条库/已知卡集/链接开关）为键，双预算 `CACHE_LIMIT=8192`、`CACHE_LINES=100_000` 淘汰；`Transcript::window` 只克隆视口内行段，滚动不重排长历史。内容分三态：气泡（仅 Done/Error 定稿出正文，本人右对齐 2/3 宽、他人左对齐 8/10 宽、连发 5 分钟一段或按任务归属连接）、单行系统记录（`✓/X/?`）、按卡归组的折叠通知（`←/↳/<</→` 方向箭头，追问不接展开）。产出五类热区：`NameMark`（点名字补 @）、`ReplyMark`（↩ 引用进输入框）、`AskMark`（⚠ 报错转交 rumi）、`LinkMark`（正文词条）、`NoticeMark`（通知展开）；`RefCheck` 对查无此卡标红、缺失笔记只灰化。
- **词条/链接点击动作（notes.rs + transcript.rs + term_links.rs 协同）**：transcript/notes 产出的热区由 frame/input 换算成屏幕命中。notes 详情把词条（`Action::DictLink`）、相关任务（`Action::JumpTask`）登记成命中，已登记链接换金色；`follow_dict_link` 按 `LinkKind` 分派（URL→浏览器、Task/Note→选中、ExecutorActionConfirm→发 `ClientMsg::ExecutorActionConfirm`）。外部链接经 `term_links` 协议白名单与控制字符校验后交系统浏览器或新终端。旧待决 confirmation 词条层（`rumi://term/v1` URI、`ACTIVE_QUESTIONS`/`DRAWER_DEPTH`/`CONFIRM_WAIT` 二次确认、`ClientMsg::TaskAnswer` 作答、`Detail::AnswerOption`/`Action::NoteAnswer` 命中）已随确认机制整体移除。
- **笔记编辑与 Hub 的交互（notes.rs）**：本模块是**只读**列表 + 详情渲染，不做笔记正文编辑；与 Hub 的交互体现在两处——① 远端/本机双源：`set_remote` 换源清缓存，`request_visible`/`apply_loaded` 用请求 id + 源校验异步列目录/读正文，丢弃陈旧结果；② 笔记↔任务关系：`link_note_to_task` 走 CLI 同一条 `task_ops::link_task` 写盘，`attach_note_link` 本地即时同步不等 Hub 回推。节流 `SCAN_INTERVAL=1s` 避免逐帧扫盘，搜索按 mtime 增量建正文索引、OR 分词且搜索时忽略分类收窄。真正的笔记写入由 agent 笔记工具/Hub 承担，TUI 不另造状态机。

---

本组覆盖 TUI 客户端的四个核心文件：`mod.rs` 是会话事件循环（键盘、网络、任务完成统一为 Note，主循环不 sync 等 LLM）；`input.rs` 是从事件循环拆出的输入职责（按键/鼠标/粘贴分发、输入编辑、历史与点击动作）；`markdown.rs` 把 Markdown 事件流渲染成带样式与可点链接的终端行；任务/笔记/cron 详情行序列由 `detail.rs` 与 `detail_doc.rs` 构建。绘制本身在同目录其他部位文件（frame/paint/tasks 等），本组不做绘制。

### `src/client/tui/input.rs`（1568 行）
- 读取深度：全文读取（1–1424 行，分页读完：1–588、589–1090、1091–1486）。
- 职责：从事件循环拆出的输入层：把 crossterm 事件转成 Note、按当前 UI 焦点（Mull 抽屉、进展抽屉、任务页、聊天输入）分发按键与鼠标，管理输入框编辑、附件粘贴、历史持久化、复制与点击跳转，以及空闲 Ctrl-C 的二次确认退出。
- 关键类型/函数/常量：
  - 常量：`INPUT_HISTORY_LIMIT = 200`（L6，历史条数上限）；`EXIT_CONFIRM_WAIT = 3s`（L8，Ctrl-C 二次确认窗口）。
  - 历史与按键去重：`InputHist`（L11，items/pos/one_shot）、`OneShotKeys`（L18，iTerm key-release 场景按 held 集合去重，press/release L71/L75）；`load_persisted_history`（L27）/`save_persisted_history`（L42）读写数据目录 `input-history.json`（路径函数 L23）。
  - 事件入口：`is_paste_key`（L63，Ctrl/Cmd+V）、`input_note`（L71，粘贴键转 `Note::Clipboard`）、`LocalPaste`（`held`/`consumed` 两态，纯判定 `step(v_down, cmd_down, has_text)`：按下沿 + Cmd + 无文字 + 未被粘贴事件接管才对一次粘贴，按住不重复、松开清零）、`spawn_keys`（独立线程 poll crossterm（常 200ms，本机 macOS 自检开时 40ms 以抓住快点按），注入 SUPER 修饰、过滤非滚动/左键鼠标事件后送 Note 通道；读到 Paste/粘贴键时 `note_event_paste` 让开本次按下，poll 超时且本机 macOS 时自检 HID 的 V 键补一次 `Note::Clipboard`）。
  - 粘贴：`paste_text`（L91，CRLF 归一；整段就是一个附件（文件路径／`file://`／裸链接，判据 `attachments::attachment_like`）时交给 `insert_own_line` 让它独占一行，其余正文照旧插到光标处，只在贴着路径标签的边界补空格）、`apply_paste`（L129，剪贴板文字走 `paste_text`，只有图时走 `attach_image`，错误写 `ui.toast`）、`attach_image`（L139，截图落成 `~/.rumi/cache/clipboard/clipboard-N.png` 临时文件，再 `insert_own_line` 把路径当附件 token 插到光标处，不往 `ui.images` 撑东西）、`insert_own_line`（L164，附件独占一行：该行前面有正文就先换行、后面有正文就再换行，整行只有它时补一个后置空格，光标停在 token 末尾或后面新起那行的开头）、`clipboard_placeholders`（L188，输入里有没有指向截图目录的图片 token）、`collect_images`（L195，把这类 token 按 `ui.clipboard_dir` 读回 `Image` 并从文本里剔除，读不到/超限就整条拒发＋输入框留稿）、`tidy_text`（L219，剔除后每行压空格并去掉空行，独占一行的附件删后不留空行）、`submit_images`（L227，含图 Ask 的发送：斜杠命令拒发、outbound 分段校验、`frame_of` 预检、track_chat 记账）。输入框里截图就是文字：`attachments::clipboard_tags`（L163）认出这些路径 token，显示成 `[📷 clipboard-N.png]`，退格一次整块删掉（连带它独占的那一行）。已输入的字不会被附件覆盖：标签只认路径式开头的 token（`/`、`~/`、`./`、`../`、`file://`），`看看这个/Users/a/b.pdf` 这种连写仍按正文显示；在 token 边界敲字时 `insert_at`（L993）先补一个空格，删附件与正文之间的换行时 `attachments::erase`（L256）换成空格。
  - 退出确认：`is_ctrl_c`（L238）、`exit_confirm_wait`（L247）/`expire_exit_confirm`（L253）供主循环取 deadline；`handle_key`（L264–422）是总分发：Ctrl-R 切 Mull、Ctrl-C 先 request_stop 再二次确认退出、复制键、鼠标选择/点击/滚轮、Paste 分流；任何非 Ctrl-C 输入都清掉待确认退出。
  - 复制：`is_copy_key`（L409）、`copy_chat`（L442，优先级：选中文案 > 追问草稿 > 主输入）、`selected_chat_text`（先对话区选区、后详情面板选区）、`copy_text`（arboard 写系统剪贴板）。鼠标左键按下时按落点定归属（对话区 / 详情正文），拖选终点收敛在归属区内，松开只复制归属区的选区；详情里按下与抬起命中同一个链接标记时按点击处理（跟随链接、不复制），指针在链接命中区内抖动也算点击。
  - 房间/任务页键位：`room_key_tracked`（L483–805）：任务页 Tab/BackTab 切页并刷新（Tasks/Crons/DeletedTasks 请求）、列表导航与 n/o/空格/d/r/e/t/v/g 等控制键、笔记聊天模式；主输入 Enter 提交（补全命中先应用、断线留稿）、Tab/Ctrl-Space 补全、Shift-Enter 换行、Backspace 移除图片/按附件整体删除、Ctrl-U/W/K/A/E 编辑、Up/Down 走补全或历史 `recall`（L1042）、Esc 请求停止。
  - 点击动作：`click_notice`（L808，折叠通知展开/折回）、`click_link`（L825，词条链接跳卡/跳笔记，Note/Task 先切 Tasks 页）、`notice_key_event`（L852，Ctrl-O 全部展开/折回、t 跳选中通知的卡）、`click_reply`（L913，引用回复）与 `strip_reply`（L935）、`click_name`（L952）→`insert_mention`（L966）。
  - 编辑原语：`insert_at`（L1003）、`delete_word`（L1009，附件 tag 整体删）、`byte_at`（L1035，字符光标→字节偏移）、`wheel`（L1064）/`scroll_by`（L1078，上滚离底、下滚到底恢复 follow）。
  - 测试（L1195–1486）：Mull 快捷键不吞字母、Tab 切页才刷任务、TasksPacked 协商、笔记聊天输入/提交/Esc、追问草稿粘贴与复制、选区复制优先等 12 个用例。
- 上下游：`use super::*` 拿 UiState/Note/Inflight 等；依赖同目录 attachments、clipboard、completion、commands、progress、term_links、frame、outbound、activity、mentions、net_apply、transcript，及 `rumi_core::protocol/wire`、arboard、crossterm。被 `mod.rs` 主循环调用（spawn_keys/handle_key/历史读写/exit_confirm），transcript.rs、attachments.rs 等复用其编辑与粘贴原语。

### `src/client/tui/markdown.rs`（1468 行）
- 读取深度：全文读取（1–1468 行）。
- 职责：TUI Markdown 渲染管线：用 pulldown-cmark 事件流（经 `DisplayMarkdown` 预处理）生成带样式、悬挂缩进与平行链接数组的 `MdLine` 序列；支持列表/引用/表格/行内样式，叠加词条、@提及、笔记/任务/网址链接，并过滤 emoji。
- 关键类型/函数/常量：
  - 行模型：`MdLine`（L20，spans + hang 悬挂缩进 + 与 spans 平行的 `links: Vec<Option<DictLink>>`，本层只带出链接不动作）；`dim_missing_notes`（L61，把缺失笔记名跨 span 染暗）。
  - 入口：`paint_markdown`（L127）→ `paint_markdown_with`（L128，note_links 开关：笔记阅读页反引号精确命中笔记全名才挂 Note 链接）→ `paint_markdown_with_note_check`（L131–517，主状态机：styles 栈、list_stack、quote_depth、link_stack、TableBuild；Strong 在正文色上抬到 self_corner 纯白、Heading 只加粗不含下划线且标题前留一个空行、标题后紧跟正文不再额外留白、Rule 画 `"─".repeat(12)`（L445）；段落、列表、引用、代码块、表格之间统一单空行并压缩连续空行；SoftBreak 保留换行，段内单换行不合并，紧排列表项不留空行，源为 loose list 时项间保留空行，嵌套列表固定 2 空格缩进；代码块与表格内原有换行/缩进/空格原样保留；数学/HTML 按文本着色）。
  - 行构建：`line_plain`（L519）、`ensure_line_start`/`ensure_newline`/`ensure_blank_gap`/`ensure_heading_gap`（L535/L544/L553/L571，块间保证恰好一个空行并压缩多余的尾部空行）、`write_line_prefix`（L575，引用 `│ ` 前缀 + 列表缩进/序号/`•`/`-` 记号并累计 hang）、`append_text_mode`（L651，逐行保留换行与空行）/`append_text_line_mode`（L714）。
  - 行内代码与链接：`append_inline_code`（L665，code_bg 底色 + 两侧 pad 空格；反引号内整名笔记/任务号/rule 码整段挂链接）、`inline_code_style`（L730）、`paint_mentions`（L739）、`linked_plain_spans`（L747，任务详情正文专用：只链笔记/任务/网址不高亮普通词条）、`paint_inline`（L800，@提及、`【词条】`、`#词条`、裸链接、词典自动匹配；词条只加下划线不改字色）、`mention_at`（L895，按已知名字最长匹配，否则校验 valid_name）。
  - 表格：`ListState`（L929）、`TableBuild`/`TableRow`/`TableCell`（L935/L943/L950，格内 spans 与 links 平行保存，表格里的 Markdown 链接不因排版丢失）、`flush_table`（L1017）、`render_table`（L1038，Unicode 边框 ┌┬┐/├┼┤/└┴┘、表头加粗、逐格 wrap_spans 多行对齐）、`fit_columns`（L1138，overhead = 3*列数+1，超宽逐次削最宽列）、`border_line`（L1159）、`align_cell`（L1182，左/右/居中对齐补空格）。
  - emoji 过滤：`strip_emoji`（L1210，可选折叠残留空格）、`consume_emoji`/`consume_emoji_tail`（L1228/L1252，keycap、区域指示符旗、ZWJ 序列、肤色/变体选择符/tag）、判定函数 `is_keycap_base` 等（L1279–1327；emoji 基码位含 0x1F000–0x1FAFF、0x2600–0x27BF 等区间）。
  - 测试（L1303–1468）：表格格内 Markdown 链接保留、换行后链接仍跟随、纯文本格不带链接、笔记全名必须是完整 token（前缀/下划线续接/空名不认），以及段落/标题/紧排与嵌套列表/loose list/引用/代码块/表格的精确空行与缩进断言。
- 上下游：依赖 `pulldown_cmark`、ratatui Style/Span、unicode-width，`crate::presentation::{glossary, links, markdown::DisplayMarkdown}`，同目录 `paint::{span_width, wrap_spans, wrap_spans_links_hanging}`（后者 L206，换行时同步切分平行 links 数组） 与 UiState/dictionary/palette。被 transcript.rs（聊天气泡）、tasks.rs、notes.rs、cron.rs 调用生成可绘制行；产出的 links 由 frame/input 的点击层消费。

### `src/client/tui/mod.rs`（1022 行）
- 读取深度：全文读取（1–1034 行，分页读完：1–524、525–963、964–1021）。
- 职责：TUI 会话事件循环与模块根：声明全部子模块，`run_client` 建终端/通道/UiState，用 `tokio::select!` 汇合键盘、网络、定时器与任务完成事件（统一 Note），管理前台/侧线/后台三槽加语音的执行池、断线重连与 `/hub` 切换、限帧绘制；绘制不在本文件。
- 关键类型/函数/常量：
  - 常量：`WHEEL = 3`（L63，滚轮步长）；`DETAIL_BOTTOM_PAD = 5`（L64）；`RECONNECT_MAX = 6`（L65）；`RECONNECT_STABLE = 8s`（L66，连稳此时长重置失败计数）；`FRAME_MIN = 16ms`（L1006，约 60fps 限帧）。
  - 定时器（run_client 内）：version_check 3s（L244）、job_heartbeat 30s（L247，向 hub 上报持有的 job，对抗 180s 租约）、cron_queue_check 5s（L249，排队超 `CRON_QUEUE_GRACE_MS` 的 cron 卡跳过）；thinking 动画 80ms（L366）、progress 抽屉 1s（L370）触发重绘。
  - 模块声明：绘制/呈现侧 activity、attachments、clipboard、composer、detail、dictionary、frame、markdown、notes、outbound、paint、progress、mull、status、suggest、task_followup、task_view、tasks、term_links、transcript（L40–59）；逻辑侧 agents、commands、completion、cron、hub、input、jobs_queue、jobs_run、mentions、net_apply、reconnect、state、terminal（L68–80），并 glob re-use。
  - `run_client`（L98–1003）：注册 device_state/TuiJobsCache、RawTerm::enter、spawn_keyboard_probe（探测结果回来才 spawn_keys）、构造 UiState（session=`tui-{pid}-{nid}`、hub_chain 来自 `hub_candidates` 回落链、LocalLimits 只读一次盘）、term_uri Bridge 外部链接入口、LLM 预热；主循环 dirty+`frame_due` 限帧绘制，`tokio::select!`（biased）收 Note。
  - Note 处理：`Key`（handle_key 后处理 want_reload/want_update/stop_side/stop_queued/want_join/want_reconnect/hub_switch，历史长度变化即落盘）；`Boot`（成功换 net_tx/net_loop、切 hub 时清缓存写 prefer-hub、pump_job/pump_backgrounds、重放 pending_sends；失败记 conn_error 并 schedule_reconnect）；`Srv`（Job 按 voiced/DM/后台/前台 admit 分派：Skip/Queue/Start/Side；Followup 吸收进槽位、Cancel 停各槽、Cleared 丢弃对应工作）；`Down`（挂起在途、语音回队、气泡置 Error、排重连）；`JobIdle/SideIdle/VoiceIdle`（清槽后 pump 前台/后台/侧线）；`TermOpen/Clipboard/Notes/Update`。
  - 帧闸：`frame_due`（L1009）/`frame_wait`（L1014）；`handle_cmd`（L1020，转发 commands::handle_cmd）；`apply_update_result`（L1029）。
- 上下游：依赖 crossterm/ratatui/tokio，`rumi_core::protocol/wire`，`crate::{agent::llm, cli::ensure_hub, client::{execution, mention, run_log, theme, device, term_uri}, ledger, limits, update, device_state}`。入口被 `src/cli/mod.rs` L216 调用（返回值决定是否重启进程）；作为模块根向所有 tui 子模块提供 UiState/Note 等共享类型（state.rs 定义）。

## 本组要点 · 09c（供主文档）

- **事件循环结构**（mod.rs）：一切皆 Note——键盘线程（input::spawn_keys，200ms poll）、net_loop 的 Srv/Boot/Down、任务完成 JobIdle/SideIdle/VoiceIdle、外部终端链接 TermOpen、定时器全部汇入一个 unbounded 通道，`tokio::select!(biased)` 单点消费；主循环不 sync 等 LLM。执行池分前台 inflight、侧线 side、后台 backgrounds（上限来自 LocalLimits 配置快照）与 voices 语音槽，Job 按 admit 规则 Start/Queue/Side/Skip；30s 心跳对抗 hub 180s 租约，5s 检查跳过超时 cron 排队卡。绘制与事件解耦：dirty 标记 + FRAME_MIN=16ms 限帧（约 60fps），滚轮/键盘高频事件合并成一帧。断线重连指数退避（RECONNECT_MAX=6，连稳 8s 重置），`/hub` 切换先登记后连、连上才换链清缓存。
- **输入编辑与命令分发**（input.rs）：handle_key 按焦点层层短路——Mull 抽屉（Ctrl-R）> Ctrl-C（先停任务，无可停则 3s 窗口二次确认退出）> 复制 > room_key_tracked（进展抽屉、任务页控制键 n/d/r/空格/Tab 等）> 主输入编辑。编辑以字符光标 + byte_at 换算，附件 tag 作为整体删除/移动/吸附；Enter 提交先应用补全命中，断线留稿；历史 200 条持久化到 input-history.json。鼠标支持选区复制与四类点击（通知展开、词条跳卡/笔记、引用回复、名字@提及）。命令解析在 commands 模块，本层只分发。
- **Markdown 渲染管线**（markdown.rs）：DisplayMarkdown 预处理 → pulldown-cmark 事件流 → 样式栈/列表栈/引用深度/链接栈状态机 → `MdLine{spans, hang, links}` 序列；links 与 spans 平行，渲染层只携带 DictLink 不执行动作，点击由 input 层消费。行内叠加 @提及、`【词条】`/`#词条`、词典自动链接与裸链接（词条只加下划线）；反引号内整名笔记/任务号整段可点；表格按 3*列+1 边框开销自适应削宽、逐格换行对齐；emoji（含 ZWJ/旗帜/keycap 序列）统一过滤。

---

本组覆盖 TUI 客户端里四块相对独立的职责：`/hub` 命令的候选列表、懒探测与切换（hub.rs）；一次提交从发出到收口的活动追踪与执行池展示（activity.rs）；输入框的 `/`、`@`、`#` 补全（completion.rs）；以及所有 `ServerMsg` 落地为气泡与页面状态的总入口（net_apply.rs）。它们共同体现 TUI 的口径：主循环只读缓存不做阻塞 IO，网络回执按 id 对账，历史与实时消息走同一条落地路径。

### `src/client/tui/hub.rs`（878 行）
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

### `src/client/tui/activity.rs`（428 行）
- 读取深度：全文读取（1–831 行）。
- 职责：追踪「一次用户提交」的生命周期（等待收件→已收件→关联执行 job→终态收口），据此决定输入框上方活动行显示什么、哪些过程气泡该露出；并把 Hub 下发的 TaskPool 渲染成执行池占用图（旧 hub 单行槽位、新 hub 按设备身份分格，另有版本号下方竖排的设备行）。
- 关键类型/函数/常量：
  - 提交状态机：`Submission { scope, peer, local_id, id, active_job, settled_jobs, stop_requested, stop_sent }`（L10）；`message_id()`（L21，`chat-v1-<epoch>-<hash>` 或 `<nid>-<hash>`）；`sending()`（L31，落 Human 气泡并登记提交）；`acknowledged()`（L63）；`forget_submission()`（L73）；`sync_submission()`（L84，settled/终态即清）；`settle_submission()`（L124，按 TaskPool turns 的 submission_id↔job_id 对账，终态 Done/Error/Accepted/Blocked 收口）；`job_matches_submission()`（L184）；`active_submission_job()`（L192）、`submission_job()`（L202）；停止三件套 `pending_stop()`（L214）、`request_submission_stop()`（L221）、`submission_stop_sent()`（L227）。
  - 展示判定：`submission_bubble()`（L233）、`submission_status()`（L271，三档文案：「等待 Hub 收件」→「正在理解请求」（已收件未关联 job，覆盖 @执行器语义路由与派单排队）→气泡 status 或「处理中」）；`latest_dialogue()`（L289）；`show_process()`（L306，Thinking/Streaming 过程气泡只对最新对话露出，未知关联（旧 hub）不复活历史工作）；`pool_bubble()`（L334）、`pool_active()`（L355）。
  - 活动行与扫光：`pool_line()`（L366，输入框上方一行：设备占用＋工作状态）；`spotlight_spans()`（L393，加载行扫光：周期 `n + 8`（L397），帧位 `now_ms() / 80` 即每 80ms 走一格（L398），亮度按与亮心距离分五档，重绘不加速）。
  - 执行池渲染：`pool_spans()`（L420，有 devices 走新路径否则 legacy）；`legacy_pool_spans()`（L431，●/○ 槽位单行）；`pool_device_cells()`（L458，按设备身份 `owner/device`（node）分组，旧 hub 无 node 回退机名，避免同机双 agent 名字串位闪烁）；`device_cell_spans()`（L510）；`device_pool_spans()`（L543）；`pool_device_lines()`（L578，一设备一行右对齐挂版本号下方，仅有任务在跑时出现，空闲整块不画）。
  - 测试（L614–831）：同机双 agent 归属、24 轮乱序快照配对恒定、旧 hub 机名回退、已收件显示「正在理解请求」、TestBackend 验证设备行位置与右对齐、空闲隐藏设备块。
- 上下游：依赖 `rumi_core::protocol`（Phase、Scope、TaskPool、TaskPoolDevice、nid、now_ms、device_agent_target）、`super::{paint, visible, Bubble, Kind, UiState}`、`transcript::working_line`、`tasks::Page`；被 `net_apply.rs`（acknowledged/settle/sync）、`commands.rs`/`input.rs`（sending、stop）、`transcript.rs`（show_process、latest_dialogue）、`frame.rs`（pool_line、pool_device_lines）使用。

### `src/client/tui/completion.rs`（790 行）
- 读取深度：全文读取（1–778 行）。
- 职责：输入框补全引擎：按光标所在词识别四类槽位——`/` 命令、`@` 提及（执行器或裸 @ 人名）、`/name` 参数人名、`#` 词条/笔记——生成候选（Hit）并支持 Tab 应用与循环选择。`#` 路合并词条库（R- 且 entry:true）与 R-/P-/A- 笔记篇并按 mtime 新→旧排序、同篇去重；`@` 边界与发送侧 `locate_mention` 一致（中文紧贴触发、ASCII 紧贴如邮箱不触发）。
- 关键类型/函数/常量：
  - 类型：`Hit { show, hint, replace, start, end }`（L16）；`Slot` 四变体 Cmd/At（含 bare）/Name/Hash（L24）。无模块级数值常量（测试常量 `BASE_SECS = 1_700_000_000` 在 L462）。
  - 入口与应用：`complete_input()`（L6，Tab：应用选中项；无名且空输入时补 `/本机名`）；`hits()`（L48）、`hits_for()`（L59）；`pending_completion()`（L286，供suggest预览）；`selected()`（L296）；`apply_hit()`（L305，按字符位换算字节区间替换）；`sync_comp()`（L314，槽位 key 变化即重置 comp_i）；`already_complete()`（L266，唯一候选已打全就不再弹）。
  - 各路候选：`cmd_hits()`（L128，COMMANDS 表前缀过滤，未命名时 name 优先）；`hash_hits()`（L81，词条＋笔记两路合一，词条形态 `#词条名` 优先占位去重）；`by_recency()`（L115，mtime 降序→篇名升序→无 mtime 表行最后）；`agent_hits()`（L208，来自 `mentions::executor_names`，rumi 标「会话助手」）；`peer_hits()`（L227，在线人名去重排序）；`name_arg_hits()`（L163）、`host_hit()`（L175）、`naming_arg()`（L203，`/名称`|`/name`）。
  - 槽位识别：`slot()`（L334，行首 `/`；`@` 前缀或词内光标前最后一个 `@`（前一字符非 ASCII 名字字符才触发）；`#` 前缀；name 命令后的裸词）；`word_bounds()`（L389）；`gap_name_slot()`（L401，`/name ` 后空白处也开列）；`name_cmd_before()`（L430）、`is_name_cmd()`（L452）。
  - 测试（L457–778）：房间 @ 只列执行器不列人/设备/别名、中文紧贴 @ 触发且与发送侧边界一致、邮箱形态不触发、mull 不是斜杠命令、退役命令不出现、`#P-` 摘要 hint、窄窗口单行截断、mtime 排序、表行垫底、A- 空库、词条/笔记同篇去重、词条不丢。
- 上下游：依赖 `super::commands::{Command, COMMANDS}`、`super::mentions::executor_names`、`super::dictionary`（entry_completions/note_completions、ENTRY_PREFIX、HASH_PREFIXES）、`crate::client::mention::name_cont`、`rumi_core::protocol::is_rumi`；`mod.rs` 以 `use completion::*` 并入，`input.rs`（Tab/光标）、`suggest.rs`（候选清单渲染）使用。

### `src/client/tui/net_apply.rs`（718 行）
- 读取深度：全文读取（1–699 行）。
- 职责：网络消息落地总入口：把每条 `ServerMsg`（及重放的 `Hist`）转成 TUI 状态——气泡增改、任务/cron 页同步、执行池更新、提交对账、改名/在线名单/清屏等。核心口径：同 id 消息幂等更新同一颗气泡；终态气泡「归档」到活动气泡之前（park_above_live）；历史与实时走同一条 apply 路径，旧记录缺 tag 时按协议级 legacy 前缀回退归类。
- 关键类型/函数/常量：
  - 请求与清屏：`tasks_request()`（L5，按能力选 TasksPacked/Tasks）；`apply_cleared()`（L13）/`bubble_in_clear()`（L24，Room 全清、Dm 只清对应对端）。
  - 兼容与去重：`soft_tag()`（L35，旧记录无 tag 走 `protocol::legacy_tag/legacy_task_id`）；`seen_hist()`（L51，按 id/文本+ts/相位+turn 统计判重，自己待发的消息不算已见）。
  - 主分派 `apply_server()`（L98–476）：MullResult/LoopIntents/LoopIntentReviewed → mull 状态机；TaskMerged/Sys → 系统气泡；Tasks/TasksPacked（解压失败只 toast）→ task_pool＋tasks.sync＋sync_submission；DeletedTasks/TaskDetail/Crons → 任务与定时页；Ok → 登录快照（名字、epoch、peers/agents/devices/backends、房间与 DM 历史回放）；Err/ChatRejected → toast＋恢复待发输入；Presence/Name（改名同步旧气泡 from 并 save_name）；Msg → 自己消息对账 pending_send＋acknowledged，同 id 重投只改原气泡（补 tag/task_id），人名非法来源归执行器通知；Prog → settle_submission 后按相位更新：Streaming 追加、Replace 整体替换、Done/Error 收口归档，「断线取消」/STOPPED 前缀的 Error 把已有正文的气泡转 Done 保留正文，Thinking/Note 只更新工作状态；DeviceUpdate/Plan/Job/Compact 等执行端专属消息在此忽略。
  - 工作状态文案：`work_status()`（L478，「当前：」主行＋步骤结果轨迹最多 6 条（L538）＋「接下来：」最多 3 条（L575）、每条截 96 字符（L578））；`is_step_result_line()`（L560，`名 · 完成/失败/过/未确认` 形态）；`normalize_step_progress_text()`（L573，走 `ledger::step_summary::progress_text`）。
  - 落地辅助：`park_above_live()`（L581，插到活动气泡之前，`transcript::insert_at_before_live`）；`apply_hist()`（L589，四种 Hist 转对应 ServerMsg，Prog 的 turn 统计剥离旧后缀并组 TurnDetails）；`dm_peer()`（L685）；`visible()`（L696，Room 或带执行器会话 tag 的 Dm 才可见）。本文件无模块级常量。
- 上下游：依赖 `super::*`（UiState、Bubble、Kind、transcript、commands 的 restore_pending_send/save_name 等）、`rumi_core::protocol`（ServerMsg、Hist、Phase、Scope、unpack_tasks、legacy_tag、TurnDetails、STOPPED、TAG_EXECUTOR）、`super::activity`、`crate::ledger::step_summary`、`crate::agent::tools::task::set_owner`；`mod.rs` 以 `use net_apply::*` 并入主循环（网络读线程与重连回放调 apply_server/apply_hist）。

## 本组要点 · 09d（供主文档）

- **连接管理（hub.rs）**：`/hub` 无参只读上一轮缓存并触发单线程后台探测（tailscale 快照＋每跳 400ms TCP connect），主循环零阻塞；可达性严格三档（在线/离线/口令未验），端口通≠鉴权通过，发现节点一律标「未验证」。带参切换只是登记 `HubSwitch`，真正换链仍走 `spawn_boot` 的逐跳语义；失败留原 hub 不降级；成功按「显式 --host 不写 / 合并配置 prefer_hub 节优先 / 否则写 prefer-hub.json」三档写回，并整体清空旧 hub 的气泡与页面缓存。
- **网络落地（net_apply.rs）**：所有 ServerMsg 与历史 Hist 共用一条 apply 路径；消息按 id 幂等（重投只改原气泡），终态气泡 park 到活动气泡之前保持「历史在上、活动在下」；Prog 相位驱动流式追加/替换/收口，断线取消与用户停止保留已有正文转 Done；旧记录靠协议级 legacy 前缀回退归类，不在 TUI 侧另造话术协议。
- **活动与进度（activity.rs＋work_status）**：一次提交的状态机以 TaskPool turns 的 submission_id↔job_id 对账收口，未关联 job 时显示「正在理解请求」避免假卡死；过程气泡只对最新对话露出，未知关联不复活历史工作。执行池按设备身份 `owner/device` 分组防同机多 agent 串位，旧 hub 回退单行槽位；活动行扫光按真实时钟 80ms 一格，重绘不加速。
- **定时面板（detail.rs 的 `Target::Cron`／`build_cron_view`）**：数据只来自 `ServerMsg::Crons`；启用但最近失败／受阻或连续未推进必须红色「有问题」带原因；24 小时内的下次运行合成 `cron:` 前缀只读预约行混入任务待开始组；详情「链接」节与运行历史行都可点击跳任务卡；停用/继续仅限创建者，经 `ClientMsg::CronControl` 发往 Hub。
- **补全（completion.rs）**：`/`、`@`、`#`、name 参数四类槽位统一 Hit 模型；`@` 触发边界与发送侧路由完全一致（中文紧贴触发、邮箱形态不触发）；`#` 合并词条与笔记两路、同篇去重、mtime 新→旧，全部在本地词典/COMMANDS 表上做，不发网络请求。

---

本组覆盖 TUI 的「命令与出站」「绘制管线」「本地队列与执行」「重连与状态」四条线：`commands`/`outbound`/`mentions` 负责斜杠命令分发和带来源清单的消息发送；`frame`/`paint`/`detail`/`composer`/`suggest`/`status` 负责整帧拼装、折行留白与底栏提示；`jobs_queue`/`jobs_run`/`reconnect` 负责本地执行队列、任务起跑与断线重连；`task_followup`/`dictionary`/`attachments`/`clipboard`/`terminal` 等提供追问、词条、图片路径标签与终端能力。所有模块都是 `src/client/tui` 内部（`pub(super)`）实现，共享 `state.rs` 的 `UiState`，通过 `ClientMsg`/`ServerMsg` 与 Hub 通信，不另造状态机。

### `src/client/tui/commands.rs`（733 行）
- 读取深度：全文读取（1–707 行，分 1–360、361–708 两段）。
- 职责：从事件循环抽出的斜杠命令分发与聊天发送入口：解析 `/name /hub /executor /stop /clear /reconnect /restart /reload /update /quit`，管理待确认发送帧（pending_send）的登记、退回与重连重放，以及 Esc/Ctrl-C/命令三种来源的停止请求。
- 关键类型/函数/常量：`enum Command`（L9，10 个命令）与注册表 `COMMANDS: &[CommandEntry]`（L24，含中文别名 `名称`、`q`）；`Command::parse`（L63）；`StopSource{Esc,CtrlC,Command}`（L70）、`StopTarget{Job,Task}`（L76）、`StopResult`（L81）；`request_stop`（L145，优先停活动提交→选中可停任务→本地 inflight）、`send_pending_stop`（L198）；核心入口 `handle_cmd`（L214，未知命令且未起名时当作 `/name`；退役命令走 `hub::retired_command`；自由文本经 `mentions::agent_route` 语义路由）；`restore_draft`（L310）、`restore_pending_send`（L317）、`restore_pending_sends`（L343）；`replay_pending_sends`（L349，重放条件：同 chat_epoch 前缀 `chat-v1-<epoch>-`、同 owner、30 秒内且过 `outbound::replay_check`）；`send_chat`（L380）→`queue_chat`（L398，先 `payload.check`）→`track_chat`（L427）；`set_name`（L447，禁用 `rumi` 系统名）；`hand_error`（L482，点击错误标记丢给 rumi）、`send_ask`（L511）、`chat_message`（L523，`ClientMsg::Say{ask:true}`）。测试（L534 起）覆盖同 Hub 重放、拒收退回、防篡改回执。
- 上下游：依赖 `outbound`（拼装校验）、`mentions`（路由）、`activity`（提交跟踪）、`tasks`/`task_view`（可停目标）、`hub`（/hub 命令与退役命令）、`notes`（笔记引用）、`commands::executor` 子模块、`crate::executor`、rumi-core 协议；被 TUI 事件循环（mod.rs 键盘/鼠标处理）与 `net_apply`（拒收/重连）调用。

### `src/client/tui/commands/executor.rs`（110 行）
- 读取深度：全文读取（1–110 行）。
- 职责：`/executor new <id> [职责]` 的实现：在数据目录 `executors/<id>/` 下脚手架生成执行器实例（executor.json、adapter.py、duty.md），只生成不启动、不覆盖已有实例。
- 关键类型/函数/常量：`USAGE`（L4，用法文案）；`ADAPTER`（L5，Python 适配器模板，`EXECUTOR_API = 1`，默认 `raise ExecutionError` 未实现）；`create(data, arg)`（L15）：ID 校验（1–24 个小写字母/数字/连字符、字母数字开头、`rumi_core::protocol::valid_name` 排除保留名）、查重（`executor::is_registered_active`/`is_archived_name`）、Unix 下目录权限 0o700、`File::create_new` 防覆盖写三个文件。测试（L80 起）验证多实例生成、不覆盖、非法 ID 拒绝。
- 上下游：依赖 `crate::executor`（登记查询）、`rumi_core::protocol`；仅被父模块 `commands.rs` 的 `Command::Executor` 分支调用。

### `src/client/tui/dictionary.rs`（656 行）
- 读取深度：全文读取（1–570 行，分 1–300、301–570 两段）。
- 职责：TUI 侧词条库与笔记篇名索引：从 `notes/R-<词条>.md`（frontmatter `entry: true`）与旧表格 `R-dictionary.md` 双来源建典（篇优先），另建全量 `.md` 篇名索引供 `#` 补全与笔记整名链接；按目录签名缓存、秒级节流。
- 关键类型/函数/常量：`DICTIONARY_FILE="R-dictionary.md"`（L30）、`SCAN_INTERVAL=1s`（L32）、`HASH_PREFIXES=["R-","P-","A-"]`（L58，只补全不入典）；`Completion{name,hint,mtime}`（L41）、`NoteName`（L50）、`Dictionary`（L61，含 glossary/table/notes/note_names 四份缓存）；`fingerprint`（L81，正文缓存失效判据）、`entry_completions`（L88）、`note_completions`（L106）、`lookup`（L135）、`note_named`（L145，反引号整名命中）、`note_at`（L160，正文任意位置最长整名匹配、词边界）、`match_at`（L186，委托 GlossaryIndex）；`refresh_from_data_dir`（L192）→`refresh_table`（L216）/`refresh_notes`（L232）/`refresh_note_names`（L252，只给补全前缀篇读 hint）→`rebuild`（L284）；`scan_entry_files`（L296）、`scan_note_files`（L316）、`note_file_name`（L336）。测试（L345 起）用钉死 mtime（`BASE_SECS=1_700_000_000`，L352）验证缓存失效、hint 取 summary 首分句、P-/A- 不入典、最长优先。
- 上下游：依赖 `crate::presentation::glossary`（解析与匹配核心：`entry_from_note`/`parse_entries`/`GlossaryIndex` 等）；被 `frame::draw` 每帧 refresh，`completion`（# 补全排序）、`transcript`/`term_links`（词条高亮与链接）、任务/笔记详情（`note_at`）使用。

### `src/client/tui/paint.rs`（609 行）
- 读取深度：全文读取（1–552 行，分 1–280、281–552 两段）。
- 职责：各部位共用的对齐、折行、裁切原语：详情正文留白收缩、滚动条渲染、按显示宽度折行（ASCII 整词不拆、悬挂缩进、可携带链接标记）、右对齐与截断。
- 关键类型/函数/常量：`PROMPT="❯ "`（L10）、`SCROLLBAR_RESERVE=2`（L12）、`SCROLLBAR_COLS=1`（L14）、`DETAIL_PAD_LEFT=10`（L16）、`DETAIL_PAD_RIGHT=9`（L18）、`DETAIL_MIN_CONTENT=20`（L20）、`NOTES_CHAT_PAD_LEFT=3`（L22）、`NOTES_CHAT_PAD_RIGHT=3`（L24）、`NOTES_CHAT_SCROLLBAR_RESERVE=4`（L26，=3+1）、`SUGGEST_MAX_WIDTH=72`（L28）；`detail_inner`（L36）/`detail_inner_with_pads`（L40，窄终端先减右再减左、保底 20 列、更窄退化只留滚动条 1 列不 panic）；`scrollbar`（L61，超视口才画）、`scrollbar_always`（L82，恒画、拇指变色）、`render_scrollbar`（L108）；`wrap_spans`（L137）、`wrap_spans_hanging`（L141）、`LinkedRow<T>`（L199）与 `wrap_spans_links_hanging`（L206，折行同步携带链接）；`trailing_word_start`（L302）、`word_break_at`（L320，整词搬下一行）；`span_width`（L332）、`pad_spans`（L339）、`push_side`（L346）、`align_right`（L359）、`fit`（L373，超宽加 …）、`clip_spans`（L391）。测试（L410 起）覆盖整词折行、全宽度扫描留白。
- 上下游：依赖 ratatui、unicode-width、`crate::client::theme::Palette`；被 `frame`/`detail`/`transcript`/`composer`/`suggest`/`status`/`progress`/`task_followup` 等几乎所有绘制模块共用。

### `src/client/tui/frame.rs`（471 行）
- 读取深度：全文读取（1–471 行）。
- 职责：整帧拼装：上对话正文＋下通栏底栏（输入框＋提示行），按页别（Current/Tasks/Notes）决定布局；把 transcript 折行窗口渲染成 Paragraph，并把可点标记（ask/reply/name/notice/link）换算成屏幕坐标；维护鼠标选择高亮与选中文本提取。
- 关键类型/函数/常量：`draw`（L13，主入口：清光标→dictionary refresh→`tasks::layout` 分派→底栏→pool 状态行→mull 词云→追问聚焦时切换终端光标）；`draw_chat_body`（L65，底部留 pool 状态行）；`draw_detail_chat`（L80，笔记详情＋对话双栏，左留 3 列）；`draw_panel`（L130，核心：`transcript::layout` 折行→follow/scroll 窗口→五类 marks 坐标换算→selectable_lines→选择高亮→滚动条）；`in_transcript`（L242）、`selected_text`（L248，跨行按列切片）、`slice_by_columns`（L281）、`highlight_selection`（L298，accent 底色或 REVERSED）；详情面板复用同一套坐标选区：`selected_text_in`（按任意一块纯文本行切片，行数少于可见高度时末尾按空行处理）与 `highlight_selection_in`（换原点与宽度上高亮）。`footer`（L359，非 current 页只一行提示）、`composer_lead`（L373）、`composer_bar`（L382，补全列表＋分隔线/确认横幅＋composer 行）。
- 上下游：依赖 `paint`/`composer`/`status`/`suggest`/`tasks`/`transcript`/`term_links`/`progress`/`mull`/`task_followup`/`dictionary`；被 `terminal::RawTerm::draw` 每帧调用；`highlight_selection` 亦被 `detail::Shell::paint` 复用。

### `src/client/tui/progress.rs`（127 行）
- 读取深度：全文读取（1–127 行）。
- 职责：任务进度与 transcript 的汇合：判定哪些 LLM 气泡该从对话流里静默（归任务卡管理），提供每帧一次的任务查表索引；底部 pool 状态行。`PROGRESS_PANEL_ENABLED=false` 的进展抽屉及点击/键盘绘制代码已删除。
- 关键类型/函数/常量：`State{submission,jobs}`（L17）；`TaskIndex<'a>`（`by_job` 键=(scope,peer,job 标识)、`by_id` 卡号、`chat` lane 判定；`new`、`task_of`、`card`、`chat_live`）替代逐气泡线性扫任务表；`quiet`（managed 且非聊天 lane 且 phase 为 Thinking/Note/Streaming/Replace 时折叠）；`enabled`、`draw_status`（画 `activity::pool_line`）。
- 上下游：依赖 `activity`（提交与 pool 行）、`tasks`、rumi-core 协议（Phase/Task/StepStatus）；被 `frame`（状态行）、`transcript`（quiet 折叠与任务归属）调用。

### `src/client/tui/jobs_queue.rs`（382 行）
- 读取深度：全文读取（1–408 行）。
- 职责：本地执行队列的纯逻辑：取消、清空、断线挂起与重放标记（reissue）、重试挑选、cron 排队超时跳过、前台/侧线准入决策，以及断线重连后的提示与「等价重新申请」消息构造。
- 关键类型/函数/常量：`stop_job`（L5）、`cancel_queued`（L11）、`drop_cleared_work`（L18，/clear 连带取消 inflight/side/backgrounds/queue/voices 中命中会话的非任务工作）、`reject_queue`（L59，/stop 清队列并回 Phase::Error STOPPED）；`park_job`（L73）、`suspend`（L85，断线把在跑的放回队首并全部 `mark_reissue` L105 清 job_id）、`retain_replayable`（L110，只保留自己发起的非任务非对话）、`next_retry`（L115，reissue 队首挡路时不启动）；`tracked`（L133）、`absorb_followup`（L150，hub 追问只认本进程承载的 job，转 `agent::followup::push`）；`enqueue`（L167，记 queued_ms）、`skip_stale_cron`（L178，cron 卡等待超 grace 回 `QUEUE_SKIPPED` 终态）；`enum Admit{Start,Side,Queue,Skip}`（L211）与 `admit`（L218）；`take_foreground`（L234）、`fill_side`（L239）；`reconnect_toast`（L275）、`Pump`（L288）、`note_retry_fail`/`note_pump`（L293/L312，重试失败写 Sys 气泡）；`reissue_msg`（L342，asker 必须是本人；任务/对话不自动重放；按 scope/rumi/voice/images 还原 Say/Ask/Dm）。
- 上下游：依赖 `state`（Inflight/JobReq）、`jobs_run::start_side`、`agent::followup`、rumi-core 协议；被 TUI 事件循环（net_apply、/stop、/clear、断线处理）调用，与 `jobs_run.rs` 配对构成队列→执行链。

### `src/client/tui/outbound.rs`（346 行）
- 读取深度：全文读取（1–359 行）。
- 职责：出站消息的来源校验：消息体按声明渠道（用户输入/笔记引用/提及改写/图片附言）逐段拼装成清单，发送前与重放前都必须逐段与发送意图一致、wire 等于清单拼接；不符时按渠道＋步骤出回执，不发送、不改写，原文退回输入框。不解析正文措辞——用户原文里 marker 样字句仍归用户段。
- 关键类型/函数/常量：渠道常量 `CH_INPUT="用户输入"`（L11）、`CH_NOTE="笔记引用"`（L12）、`CH_MENTION="提及改写"`（L13）、`CH_IMAGE="图片附言"`（L14）；`Segment{channel,step,content}`（L18）、`Payload{wire,segments}`（L26）及 `from_segments`（L32）、`check`（L39，逐段比对＋拼接核对，回执含 40 字符片段）；`Intent{text,runner,note,mention}`（L81）；`say_segments`（L89，顺序：提及改写→笔记引用【笔记引用】note:X 包装→原文直传）、`compose_say`（L125）、`ask_segments`（L130，空文本用 `IMAGE_ONLY_REQUEST` 附言）；`wire_receipt`（L156，定位首个分歧、超出清单归「清单外追加」）；`notice`（L183，Sys 气泡回执）、`reject`（L204）、`replay_check`（L218，重放帧须仍等于清单且正文出自留存原文，提及切片用 mention 边界核对）。测试（L247 起）覆盖篡改指认、marker 样原文不误判。
- 上下游：依赖 `crate::client::mention`、`crate::prompts::runtime::IMAGE_ONLY_REQUEST`、`state::PendingSend`、`commands::restore_draft`；被 `commands`（queue_chat/replay）、attachments 图片发送路径使用。

### `src/client/tui/composer.rs`（207 行）
- 读取深度：全文读取（1–278 行）。
- 职责：输入行的渲染：光标块、占位文案、补全 ghost 后缀、多行折行（向上撑开、超上限跟光标滚）；对话页与详情追问行共用同一份折行/光标实现，并把光标位置记入 thread-local 供终端光标定位。
- 关键类型/函数/常量：`INPUT_MAX_ROWS=6`（L10）；`LAST_CURSOR` thread-local（L14）；`cursor_offset`（L17）、`followup_cursor_offset`（L23）；占位常量 `FOLLOWUP_HOLD="这张卡不能追问 · 换一张卡"`（L33）、`FOLLOWUP_FOCUSED_HOLD="回车提交追问 · Esc 退出输入"`（L35）；`lines`（L37，输入行；粘贴的截图以路径占位在正文里，经 `insert_own_line` 独占一行，显示成自己的 `[📷 …]` 行，只有重放挂起含图消息时 `ui.images` 才会多出图片行）、`input_lines`（L60，未起名占位 `/name`，经 `attachments::display` 换图片标签）；`followup_lines`（L76）、`followup_rows`（L95）、`followup_idle`（L111，未聚焦 dim 预览＋「i 继续」）、`followup_hold`（L124）；核心 `draw_lines`（L132，唯一折行实现：宽字符计宽、换行、光标块、ghost、超 6 行滚动窗口、首行 `❯`/续行 `↑` 标记）；`ghost_suffix`（L256，补全选中项未打完的后缀）。
- 上下游：依赖 `paint::PROMPT`、`attachments`（显示映射）、`selected`（补全选中）；被 `frame`（composer_bar/光标）、`task_followup`（draw/input_rows）调用。

### `src/client/tui/state.rs`（292 行）
- 读取深度：全文读取（1–292 行）。
- 职责：TUI 全部共享状态定义：气泡、待确认发送帧、在跑任务句柄、事件枚举 Note，以及聚合根 `UiState`（连接、输入、任务页、绘制标记、词典、hub 候选链等）；另提供单测空状态与行内链接环境开关。
- 关键类型/函数/常量：`enum Kind{Human,Llm,Sys}`（L6）；`Bubble`（L13，含 tag 机器标记：空/`executor`/`dispatch`，及 task_id 卡号）；`PendingSend`（L30，留存原文＋来源清单 segments＋mention 边界，供重放校验）；`Inflight`（L42，cancel watch、JobReq、gen、共享 RunLog）；`enum Note`（L50，事件：Key/Keyboard/TermOpen/Clipboard/Boot/Srv/Down/JobIdle/SideIdle/VoiceIdle/Update/Notes）；`UiState`（L64，约 70 字段：name/session、pending_send/chat_epoch、conn_error 常驻断线原因、hub_chain/hub_connected_index/hub_explicit/hub_switch/hub_peek、limits 本机执行位快照、五类点击 marks、selection、dictionary/mull/tasks/term_links/progress/transcript_cache 子状态、exit_confirm 空闲 Ctrl-C 待确认）；`bare(name)`（L157，#[cfg(test)] 空状态不读盘）；命中结构 `AskHit/ReplyHit/NameHit/NoticeHit/LinkHit`（L228/L235/L242/L249/L258）；`note_inline_links()`（L266，`RUMI_NOTE_INLINE_LINKS=0/false/off` 关闭，默认开）。
- 上下游：依赖 rumi-core 协议、`crate::client::device`（HubCandidate/Device）、`crate::limits`、theme、各子模块 State；被本组所有模块及整个 tui 引用，是事实上的中枢数据结构。

### `src/client/tui/status.rs`（312 行）
- 读取深度：全文读取（1–312 行）。
- 职责：底栏提示行：按页别与状态（toast、排队条目、连接中/未连上、补全/图片持有、删除二次确认）拼快捷键提示；后台任务徽标与红色「异常」共用同一渲染路径，另出黄色加粗「待拍板 N」。
- 关键类型/函数/常量：`selected_toggle_label`（L12，␣ 键语义：暂停/继续/启动/不可用，委托 `task_view::toggle_action`）；`hint_with_hits`（L36，核心分支：toast 提示；detail_chat 补全/图片/常规键位；tasks 页导航＋␣ toggle＋事件面板 v 回详情＋alt 全键位；未起名 /name；末尾恒有 Ctrl+R 词云）；`decision_style`（黄色＋加粗，待拍板专用）；`classify_background_task`（异常信号优先，其次 `await_owner` 归 `Decision`，最后 `Doing`）；`background_task_counts` 返回（在做、待拍板、异常）；`append_task_counts` 按 `StatusBadgeKind` 输出可在任务页点击的徽标；`shortcuts`（L146，按列宽贪心拼接「键 描述 · …」，dd 删除确认时第二个 d 高亮）。旧 `pending_tasks`（房间卡待确认迭代器）与「待决 N」g 快捷键已随确认机制移除。测试（L213 起）钉住房间提示文案与待拍板徽标样式/命中。
- 上下游：依赖 `paint::{align_right,fit}`、`tasks`/`task_view`（页别与动作）、`hits`（补全）；被 `frame::footer` 调用。

### `src/client/tui/jobs_run.rs`（259 行）
- 读取深度：全文读取（1–259 行）。
- 职责：共享执行引擎的 TUI 生命周期适配：把队列里的 JobReq 起跑成 tokio 任务（主槽/侧线/后台/语音四种），补 TUI 执行身份，泵队列填槽，并汇总本进程攥着的 job id 供心跳防误判失联。
- 关键类型/函数/常量：`RunnerLoc{bin,cwd}`（L5）；`background_count`（L10）、`background_room`（L18，上限来自配置生效值非常量）；`pump_backgrounds`（L22，限额内从队列取非前台非 reissue 起跑）、`pump_job`（L50，先处理 reissue 队首→`reissue_msg` 重发，否则 `next_retry` 起跑，返回 `Pump`）；`attach_tui_identity`（L110，补 execution_device=stable_device、execution_role="tui"）；`start_job`（L124，rumi 走 `run_rumi`、否则 `run_plain`，完成发 `Note::JobIdle`）、`start_side`（L169，共享前段 RunLog，发 SideIdle）、`start_voice`（L197，发 VoiceIdle）、`voice_job_key`（L219）；`JOB_HEARTBEAT_ACTION="job_heartbeat"`（L223）；`held_job_ids`（L228，去重汇总 queue/inflight/side/backgrounds/voices 的 job id——hub 180s 无进度判失联，本地每 30s 心跳保排队 job）。
- 上下游：依赖 `crate::client::execution`（JobReq/run_rumi/run_plain）、`crate::client::device::stable_device`、`jobs_queue`（next_retry/reissue_msg/Pump）、`state`（Inflight/Note）；被 TUI 事件循环（重连后泵、空闲泵、心跳定时器）调用。

### `src/client/tui/reconnect.rs`（642 行）
- 读取深度：全文读取（1–636 行）。
- 职责：连接生命周期：按 hub 候选链拨号与握手（Join→Executors）、指数退避重连调度（超过上限收口不再重连）、连接读写循环 net_loop（坏帧可跳过、DevicePing 即回 Pong）。
- 关键类型/函数/常量：`type Conn`（L7，读写半连接＋欢迎 ServerMsg）；`spawn_boot`（L13）；`reset_fail_streak`（L28，连上 ≥`RECONNECT_STABLE`=8s（定义于 mod.rs L66）才清零失败数）、`backoff_ms`（L32，200ms×2^(fails-1)，shift 封顶 5 即最大 6400ms）、`reconnect_toast`（L38，fails≤`RECONNECT_MAX`=6（mod.rs L65）才继续）、`gave_up_toast`（L42）；`schedule_reconnect`（L46，代际 AtomicU64 防旧重连任务抢连；放弃时 `restore_pending_sends`）；`dial_chain`（L92，逐候选试，仅瞬态失败推进下一跳，hub 明确拒绝立即终止；每轮从链首起，主 hub 恢复自然回切）、`chain_error`（L129，单候选保留旧文案，多候选串每跳原因）、`dial`（L143，ensure_hub→TCP→tune_socket→join_reply→`Executors` 上报本机执行器摘要与 MCP server 名）；`net_loop`（L182，pin 住 read future 保证取消安全，biased select 优先出站）、`read_why`（L234，io 错误中文化）。
- 上下游：依赖 `crate::client::device`（HubCandidate/stable_device/prepare_mcp_config）、`crate::client::handshake`（JoinFail/join_reply）、rumi-core tcp/帧编解码、`commands::restore_pending_sends`；被事件循环（Boot/Down 事件、/reconnect）调用，产出 `Note::Boot/Srv/Down`。

### `src/client/tui/detail.rs`（4098 行）
- 读取深度：全文读取（1–233 行）。
- 职责：Cron/Notes/Tasks 三页共用的详情页外壳：Clear＋不滚动头部＋滚动正文＋底部留白＋可选 1 行 footer；统一折行、滚动条长度口径（正文总行数含留白）、点击命中行换算与翻页键。
- 关键类型/函数/常量：`Shell{area,body,footer}`（L20）与 `open`（L45，`[Min(0),Length(1)]` 切 footer，套 `paint::detail_inner`）、`paint`（L65，折行→`row_of` 行号映射→补 `DETAIL_BOTTOM_PAD`=5 行留白（mod.rs L64）→reveal 行保证露出→写 selectable_lines/transcript_origin→选择高亮→滚动条，返回 `Painted`）；`Painted{body,start,row_of,content_length,max_scroll}`（L30）；`empty`（L152，空态清选择）、`section_header`（L163，加粗 mist）、`footer_controls`（L173，`  [名字]` 控件依次排、放不下整条丢、命中区进 `tasks.hits`）、`rule`（L209，分隔线宽度由调用方定）、`scroll_key`（L223，PgUp/PgDn 步长=视口-2 至少 1，Home/End 直达）。
- 绘制：`draw`（L228，顶部留 1 空行、左侧留 4 列；正文宽 = inner.width - 5（4 列间隔 + 1 列滚动条），滚动条贴面板最右列，高度同 inner）。
- 选择与复制（当前实现，选区存在 `State::selection_anchor/selection_end`，与对话区 `UiState::selection_*` 各自独立、互不跨越）：`draw` 记下正文区原点/尺寸与可见纯文本行（`text_origin`/`text_size`/`selectable_lines`），`in_text` 判命中，`selected_text` 按屏幕列切片出纯文本（无样式/边框控制符，保留换行与缩进），`copy_payload` 无选区时复制整篇正文；`key` 里 Ctrl+G 选中可见正文、↑↓/Shift+↑↓ 调整、Ctrl+Y 复制、Esc 先清选区；鼠标左键拖选后松开即复制，Shift+左键留给终端原生选择。
- 任务面与待拍板：`build_active_tasks_view` 把任务分为待拍板（`Decision`，标题「待拍板任务」）、异常（「异常任务」）与在做（「在途任务」）三段，抬头计数的金色待拍板与红色异常沿用 `status::decision_style` / 异常样式；任务卡正文的「当前等待你拍板确认」等金色分支同样复用 `status::decision_style`。
- 上下游：依赖 `paint`、`frame::highlight_selection`、`tasks::Action`、theme；被 `tasks`（任务详情）、`notes`（笔记阅读）、`cron`（预约详情）三页绘制与按键处理调用。

### `src/client/tui/detail_doc.rs`（1027 行）
- 读取深度：部分读取（1–160 行＋全文件符号清单）。
- 职责：详情阅读视图专用文档渲染层：剥离 YAML frontmatter 成结构化元信息（date/summary）、去掉与笔记名重复的首个 H1、拉开 H1/H2/H3 视觉层级并提取目录项（TOC）、裸露长 URL 与超长链接文字折叠为短标签而保留完整目标地址、窄栏宽表格自动降级为「每行一张小卡片（列名：值）」，并保留每行折行后的链接映射与纯文本供点击、搜索与选区复制。
- 关键类型/函数/常量：`MIN_READABLE_COL = 8`（L27）；`Frontmatter`（L29）/`summary_text`（L35）；`TocEntry{level,title,line}`（L46）；`RenderedLine{spans,links,plain}`（L54）；`RenderedDoc{frontmatter,lines,toc}`（L88）；`strip_frontmatter`（L96）/`unquote_yaml`（L129）；`render_note_doc`（L140）；`render_markdown_lines`（L156）；`render_reader_markdown`（L165，主体渲染，块间单空行、段内单换行保留、紧排/嵌套/loose 列表与代码块原样缩进规则同 `markdown.rs`）；`flush_draft`（L629）；`heading_level_num`（L675）/`heading_style`（L686）；`render_table_adaptive`（L701）/`render_table_as_cards`（L740）/`render_table_boxed`（L819）；测试自 L919 起。
- 上下游：依赖 `presentation::links`（`DictLink`/`dict_link_from_dest`）、`presentation::markdown`（`DisplayMarkdown`/`heading_matches_note_name`/`short_url_label`/`strip_emoji`）、同目录 `markdown.rs` 的表格与行原语、`paint::wrap_spans_links_hanging`、`UiState`；被 `detail.rs` 调用（L1290 渲染 Markdown 行、L1419 渲染笔记正文）。

### `src/client/tui/terminal.rs`（289 行）
- 读取深度：全文读取（1–289 行）。
- 职责：终端进入/恢复与每帧输出的底座：raw mode、备用屏、键盘增强（后台探测，Apple Terminal 跳过；iTerm2 特判）、鼠标捕获、括号粘贴的模式管理（Drop 兜底恢复）；每帧画完后把隐藏光标移回输入位置以稳住输入法候选框。
- 关键类型/函数/常量：`mouse_enabled()`（L17，`RUMI_NO_MOUSE=1` 时全部鼠标事件留给模拟器）；`command_down()`（L21，macOS 非 SSH 时经 CoreGraphics `CGEventSourceFlagsState` 查 Cmd 按下，SGR 鼠标报不带 Cmd）；`local_paste_enabled()`（macOS 且 `SSH_CONNECTION` 为空才启本机 Cmd+V 自检）、`v_key_down()`（经 CoreGraphics `CGEventSourceKeyState` HIDSystemState 查 keycode 9（V）是否按下）；`frontmost_terminal()`（NSWorkspace `frontmostApplication.bundleIdentifier` 判前台是不是终端类 App，查不到就放行；`frontmost_bundle_id()` 走 objc_msgSend + 自建 autorelease pool，sharedWorkspace 单例不能 autorelease）；`RawTerm{terminal,iterm_key_releases,_modes}`、`enter`（不等键盘增强探测，先进模式与首帧）、`spawn_keyboard_probe`（后台线程探测，结果经 `Note::Keyboard` 回主循环；已知不支持的 Apple Terminal 直接回 None）、`enable_keyboard_enhancement`（探测通过后推 flags）、`draw`（diff 后画帧并把光标移回输入位）；`keyboard_flags`、`iterm_key_releases`（仅本地 iTerm.app 且键盘增强开）；`TerminalModes`（六项模式布尔，`enter`/`restore` 逐项恢复取首错，`Drop` 兜底）。OSC 8 下发链（`links`/`LinkRun`/`link_cells`/`emit_links`）已删。
- 上下游：依赖 crossterm/ratatui、`frame::draw`；被 TUI 主循环持有（唯一的终端句柄），键盘增强判定影响事件循环的按键处理。

### `src/client/tui/attachments.rs`（398 行）
- 读取深度：全文读取（1–398 行）。
- 职责：输入框里文件路径的「标签化」：识别指向本机文件的路径 token（含引号、反斜杠转义、Finder 粘贴的带空格路径），图片显示为 `[📷 文件名]`，其余带 `/` 的路径显示为 `[📄 文件名]`，并提供光标在原始文本与显示文本间的映射、按标签整体移动/删除的原语。标签只认路径式开头的词，已输入的字不会被附件名吞掉；附件独占一行时删它不留空行。
- 关键类型/函数/常量：`Tag{range,label}`（L6）；`IMAGE_EXTENSIONS`（L11，png/jpg/jpeg/gif/webp/bmp/tif/tiff/heic/avif）；`label`（L18，图片按白名单，非图片只认带 `/` 且有扩展名的路径，排除 URL 与换行）；`reference_start`（L42，`/`、`~/`、`./`、`../` 开头判定）；`path_start`（L54，标签资格硬门槛：`reference_start` 或 `file://`，挡住 `看看这个/Users/a/b.pdf` 这类连写）；`attachment_like`（L59，整段粘贴就是一份附件 token／裸 URL，`input::paste_text` 据此让它独占一行）；`tags`（L74，核心扫描：引号/转义处理＋无引号带空格路径的逐词试探）；`starts_with_tag`（L176，首 token 即文件标签——`/` 开头文本不当斜杠命令的判据）、`starts_with_tag_path`（L180）；`snap_cursor`（L184）、`display`（L191，原文→显示文本＋光标映射）、`step`（L214，左右移动整标签跳过）、`glued_at`（L235，光标是否贴着 token 边界，`input::insert_at` 据此先补空格）、`erase_would_glue`（L242，删的是附件与正文之间的换行时换成空格）、`erase`（L256，整块吃标签＋收走它独占的行）、`alone_on_its_line`/`line_gap`（L280/L294，独占一行判据与删除范围扩大）、`expand`（L311，删除范围扩到整标签）、`clipboard_tags`（L163，按目录认出指向截图临时目录的图片 token，发送时读图并剔出正文）。
- 上下游：依赖 `input::byte_at`（字符↔字节换算）；被 `composer`（显示）、`commands`（`/` 命令与图片路径区分）、`task_followup`（编辑原语）、事件循环（光标/删除、图片发送识别）使用。

### `src/client/tui/suggest.rs`（173 行）
- 读取深度：全文读取（1–145 行）。
- 职责：补全菜单的渲染（候选由上层 completion 决定）：最多显示 5 条、选中高亮、@提及查询子串反显、# 词条限宽、设备目标展开为「agent · 设备 · 席位 · roles」、命令补全带分页指示。
- 关键类型/函数/常量：`lines`（L10，窗口起点=comp_i-4 收敛、`SUGGEST_MAX_WIDTH=72` 限 # 槽、命令槽超 5 条加「命令 i/N · ↑↓ 浏览」行）；`device_target_label`（L84，`owner/device/agent` 三段目标查 `ui.devices` 补席位信息）；`aligned_hit`（L111，show 列对齐＋2 空格接 hint）；`mention_spans`（L119，忽略大小写找查询子串、REVERSED 反显、`clip_spans` 裁切）。
- 上下游：依赖 `paint`（PROMPT/fit/clip_spans/SUGGEST_MAX_WIDTH）、`hits`/`slot`（候选与当前槽）、rumi-core 设备目标协议；被 `frame::composer_bar`/`composer_lead` 调用。

### `src/client/tui/agents.rs`（46 行）
- 读取深度：全文读取（1–46 行）。
- 职责：本机名与在线席位的文案辅助：取本机机器名并清洗为合法昵称、列出已配置执行器、生成席位详情提示（部署版本/sha/更新状态）。
- 关键类型/函数/常量：`machine_name`（`scutil --get ComputerName`→`hostname -s`→"rumi" 回退）；`cmd_trim`（子进程输出 trim）；`sanitize_name`（去空白与 `/`、截 24 字符，不合法回退 "local"）；`configured_executors`（`executor::list_active_names`）；`presence_hint`（席位的 presence_label＋roles＋deployment.summary/sha＋更新状态/失败，自己加「自己 ·」前缀）。已删 `online_label`。
- 上下游：依赖 `crate::executor`、`crate::client::device::presence_label`、`valid_name`；被启动流程（默认名）、@提及补全与席位提示使用。

### `src/client/tui/mentions.rs`（53 行）
- 读取深度：全文读取（1–53 行）。
- 职责：@提及的语义路由：把自由文本里的 `@rumi`/`@执行器`/`@名单` 解析成路由决策（发给 rumi、发给执行器、或用法错误），并提供候选执行器名单与最长名字优先的提及定位。
- 关键类型/函数/常量：`enum AgentRoute{Executor(String),Rumi,Bad(String)}`（L5）；`agent_route`（L11，`@名单` 群发须带正文→Rumi；`@rumi` 空正文报用法；含 `/` 的设备目标拒绝「须使用执行器名」；命中执行器且正文非空→Executor）；`executor_names`（L37，`ui.agents` 过滤 valid_runner 非 rumi、排序去重、RUMI 置顶）；`find_mention`（L48，名单加兼容名 "llm"、按名字长度降序交给 `locate_mention` 最长优先）。
- 上下游：依赖 `crate::client::mention`（locate_mention/mention_body/room_mention_group）、rumi-core 协议校验；被 `commands::handle_cmd`/`send_chat`、outbound（提及段）、补全使用。

### `src/client/tui/clipboard.rs`（160 行）
- 读取深度：全文读取（1–160 行）。
- 职责：系统剪贴板读取：有文字先当文字粘，剪贴板里只有图（截图）时编成 PNG，落成 `cache/clipboard/clipboard-N.png` 临时文件后以路径占位进输入框；错误统一为中文文案字符串。
- 关键类型/函数/常量：`Content`（Text/Png 两态）、`dir()`（L17，数据目录下的 `cache/clipboard`）、`save()`（L22，`create_new` 递增编号，从不覆盖旧截图）、`has_text()`（剪贴板有没有文字类型，本机 Cmd+V 自检据此让开 Terminal 原生文字粘贴）、`read()`（L48）、`encode_png()`（RGBA8 → filter 0 逐行 + zlib IDAT 的最小合法 PNG）、`push_chunk()`。
- 上下游：依赖 arboard 的 `image-data` feature（已开启）与 flate2；`dir()` 被 `tui::run_client` 初始化 `UiState.clipboard_dir`，`save()` 被 `input::attach_image` 调用，发送时按同一个目录识别占位（`attachments::clipboard_tags`）。

## 本组要点 · 09e（供主文档）

- **斜杠命令分发**：`commands.rs` 用注册表 `COMMANDS`（含中文别名）解析 10 个命令；未知 `/xxx` 在未起名时视为起名请求，文件路径标签开头（`attachments::starts_with_tag`）不当命令；自由文本不经关键词推断，走 `mentions::agent_route` 的 @提及结构化路由，默认发给 rumi。停止请求三来源（Esc/Ctrl-C//stop）统一 `request_stop`：优先停活动提交→任务页选中可停卡→本地 inflight；提交未分配时挂 pending stop 等 job id 到位再发。
- **出站防注入**：`outbound.rs` 是发送链的关卡——消息体必须等于「渠道＋步骤」来源清单的拼接，且清单等于提交时的意图；重连重放仅同 chat_epoch、同 owner、30 秒内且过 `replay_check` 的留存帧才重发，任何不符都出中文回执、原文退回输入框，不静默改写。
- **绘制管线**：`terminal::RawTerm::draw`（模式管理＋OSC 8 链接＋输入法光标回位）→ `frame::draw`（整帧拼装：tasks::layout 分派页面、transcript 折行窗口、五类点击 marks 坐标、选择高亮、通栏底栏）→ `paint.rs` 共用原语（详情留白 10/9＋滚动条 1 列、保底 20 列逐级退化；ASCII 整词折行；链接随行折行）。详情页三页共用 `detail::Shell`（头部不滚＋正文滚＋5 行底留白＋footer 控件）。`composer::draw_lines` 是对话输入与追问行唯一的光标/折行实现（最多 6 行向上撑开）。
- **队列与执行面板**：`jobs_queue`（纯队列逻辑：reissue 断线重放标记、cron 排队超 grace 跳过、admit 前台/侧线/排队决策）＋ `jobs_run`（起跑适配：主槽/侧线/后台/语音，TUI 身份注入，held_job_ids 每 30s 心跳防 hub 180s 失联误杀）。`progress.rs` 用 TaskIndex 把任务归属从线性扫改成查表，quiet 折叠任务管理的中间气泡；进展抽屉面板与恒假开关已删除。
- **追问与重连**：`task_followup` 卡在跑直投 `continue_task`，没跑则 3 秒 debounce 合并成一次带输入重启，不新建卡；`reconnect` 按候选链拨号（仅瞬态失败降级、明确拒绝即停），200ms 起指数退避、6 次收口、连稳 8s 清零，重连成功后 pending_send 校验重放＋队列 reissue 泵回。
- **状态栏与辅助**：`status::hint` 按页别/连接态拼快捷键（␣ 暂停继续、Ctrl+R 词云恒在），断线原因 `conn_error` 常驻底栏不只靠 toast；`dictionary` 双来源词条＋全量篇名索引（1s 节流、签名缓存、fingerprint 驱动正文缓存失效）；`suggest` 渲染 ≤5 条补全；`agents`/`clipboard`/`attachments` 提供机器名、剪贴板文本、图片路径标签等小能力。粘贴的截图/路径/链接按「附件独占一行」进输入框（`input::insert_own_line`），不覆盖已输入的文字。
