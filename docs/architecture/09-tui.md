# 09 · TUI 客户端

本册覆盖 `src/client/tui/` 各模块：主循环与输入、聊天转录与网络应用、笔记/任务/cron 详情与阅读视图、绘制管线、命令分发与重连。TUI 只渲染与发命令、维护本地展示状态，任务与配置状态机都在 Hub；数据经线协议读写，不直接碰 `ledger`/`hub` 内部文件。

> 现状口径：`StepStatus::NoChange` 视同已了结步骤，详情/步骤摘要显示「无需改动」，与 Skipped 同列。旧验收/确认作答链路（`TaskAnswer`/`TaskConfirmation`/词条抽屉/待决选项）已移除。

### `src/client/tui/mod.rs`

- **职责**：TUI 会话事件循环与模块根。声明全部子模块（呈现侧与事件循环侧），`run_client` 建终端/通道/UiState，用 `tokio::select!` 汇合键盘、网络、定时器与任务完成事件（统一 `Note`），管理前台/侧线/后台执行池与语音、断线重连、`/hub` 切换与限帧绘制；本文件不做绘制。
- **关键类型/函数/常量**：`run_client(opts)`；`WHEEL = 3`（滚轮步长）、`RECONNECT_MAX = 6`、`RECONNECT_STABLE = 8s`（连稳此时长重置失败计数）、`FRAME_MIN = 16ms`（约 60fps 限帧）；`CRON_QUEUE_GRACE_MS` 用于跳过排队超时的 cron 卡；`job_heartbeat` 周期向 hub 上报持有的 job，对抗 180s 租约。
- **上下游**：依赖 `frame::draw`、`commands`、`input`、`net_apply`、`jobs_run`/`jobs_queue`、`reconnect`、`notes`、`hub`、`activity`、`terminal`、`rumi_core::{protocol, wire}` 与 `client::{execution, run_log, theme, mention}`。

### `src/client/tui/transcript.rs`

- **职责**：把 `UiState.bubbles` 布局成一屏对话转录——区分气泡（人/LLM 原话）、单行系统记录、按卡折叠的通知、追问通知与待确认发送项；用「段级缓存 + 行高前缀和 + 二分视口」避免每帧重排长历史；产出可点热区（@名字、↩回复、⚠报错转交、正文词条/链接、通知展开、轮次详情）。
- **关键类型/函数/常量**：`Transcript`/`Window`/`Cache`；热区标记 `AskMark`/`ReplyMark`/`NoticeMark`/`NameMark`/`LinkMark`；`layout(ui, width)`、`turn_details_key`、`notice_key`、`is_notice`、`notice_card`、`followup_notice`。
- **上下游**：依赖 `super::paint`（fit/pad_spans/push_side/span_width/wrap_spans/PROMPT）、`super::progress::TaskIndex`、`super::activity`、`super::detail`（视图动作）、`super::attachments`、`super::dictionary`、`super::state`、`rumi_core::protocol`。

### `src/client/tui/term_links.rs`

- **职责**：把转录里的 URL 交给系统浏览器打开（macOS 用 `open`，其余平台相应命令），只在受控条件放行（前台终端、非空 URL）。
- **关键类型/函数/常量**：`open_in_browser(url)`。
- **上下游**：被 `frame.rs`、`net_apply.rs` 的点击命中与输入处理调用；依赖 `std::process::Command`、`super::terminal::frontmost_terminal`。

### `src/client/tui/net_apply.rs`

- **职责**：线协议消息到 `UiState` 的纯应用层：入会/历史/聊天/任务/设备/执行器等 `ServerMsg` 全部分派，房间与私信视图过滤、卡清理、步骤进度文本归一化、待确认发送项重放校验与断线期间的在途气泡标记。
- **关键类型/函数/常量**：`tasks_request`；`apply_cleared`/`bubble_in_clear`/`seen_hist`；`apply_server`（按 `ServerMsg` 大分派）；`work_status`/`is_step_result_line`/`normalize_step_progress_text`；`park_above_live`；`apply_hist`、`visible`。
- **上下游**：依赖 `state`（UiState/Bubble/Note）、`outbound`（发送项）、`activity`（提交同步）、`mention`、`detail`（列表回填）、`transcript`（通知缓存）、`rumi_core::protocol`。

### `src/client/tui/commands.rs`

- **职责**：斜杠命令表与处理（`/clear`、`/name`、`/hub`、`/decisions`、`/exit` 等）；待发停止请求的状态机（`StopSource`/`StopResult`）与草稿/待确认发送项恢复；`track_chat` 维护聊天跟踪与名称。
- **关键类型/函数/常量**：`Command`、`COMMANDS`；`StopSource`/`StopResult`；`request_stop`/`send_pending_stop`；`handle_cmd`；`restore_draft`/`restore_pending_send(s)`/`replay_pending_sends`；`track_chat`、`set_name`、`hand_error`。
- **上下游**：依赖 `hub`（`/hub` 切换）、`decisions`（`/decisions`）、`net_apply`、`jobs_queue`（取消队列任务）、`outbound`、`activity`、`state`、`input`、`rumi_core::protocol`。

### `src/client/tui/decisions.rs`

- **职责**：`/decisions` 命令：列出/编辑项目口径卡（`log/decision`），发命令给 Hub 并由结果回填面板；提交按结构化动作而非自由文本。
- **关键类型/函数/常量**：`command(ui, arg, net)`、`apply_result(ui, id, result)`。
- **上下游**：依赖 `state`、`detail`（面板展示）、`rumi_core::protocol`（静默 RPC 帧）；被 `commands.rs` 调用。

### `src/client/tui/notes.rs`

- **职责**：笔记目录状态与同步：定周期（`WAIT = 8s`）向 Hub 请求笔记目录与正文快照，缓存 `HubNotes`/`Snapshot`，应用结果并触发通知/刷新；读取按请求 id 防竞态。
- **关键类型/函数/常量**：`WAIT`、`Snapshot`、`HubNotes`；`note_stem`、`sync`/`sync_with`、`apply_result`/`apply_result_with`。
- **上下游**：依赖 `state`、`detail`（打开的笔记详情重载）、`rumi_core::protocol::{ClientMsg, Hist}`；被事件循环定时器与 `detail` 调用。

### `src/client/tui/input.rs`

- **职责**：输入框编辑与按键处理：历史记录持久化（`input-history.json`）、粘贴（文本/图片，占位符）、多行输入换行、附件标签快进、退出确认、按键到 `Note` 的分派（含 `/` 命令、@ 提示、回车发送）。
- **关键类型/函数/常量**：`InputHist`；`load_persisted_history`/`save_persisted_history`；`is_paste_key`、`paste_text`/`apply_paste`；`input_note`、`reset_hint`；`insert_own_line`；`clipboard_placeholders`；`submit_images`；`exit_confirm_wait`/`expire_exit_confirm`；`handle_key`。
- **上下游**：依赖 `attachments`（标签解析）、`completion`（补全）、`clipboard`、`outbound`（发送载荷）、`commands`、`detail`、`state`、`terminal`；被事件循环调用。

### `src/client/tui/completion.rs`

- **职责**：输入补全：`#`/`/`/`@` 提示符下的候选生成与已输入前缀匹配（笔记名、命令、房间人/执行器/设备名），多候选选择的 pending 状态与接受。
- **关键类型/函数/常量**：`Hit`、`Slot`；`complete_input`、`hits`/`hits_for`、`hash_hits`/`cmd_hits`/`name_arg_hits`/`agent_hits`/`peer_hits`/`host_hit`、`already_complete`、`pending_completion`。
- **上下游**：依赖 `state`、`dictionary`（笔记/词条目录）、`agents`、`mentions`、`rumi_core::protocol`；被 `input.rs` 调用。

### `src/client/tui/markdown.rs`

- **职责**：聊天与笔记正文的 Markdown 渲染到 ratatui `Line`/`Span`（标题、列表、引用、代码块、表格、行内强调/代码/链接），保留样式栈与悬挂缩进；把文本超链接显示成可点词条/URL。
- **关键类型/函数/常量**：`MdLine`；`paint_markdown`/`paint_markdown_with_note_check`；排版辅助 `line_plain`、`current_style`、`current_hang`、`ensure_*`、`write_line_prefix`、`append_text*`、`append_inline_code`。
- **上下游**：依赖 `paint`（宽度/换行）、`state`（词典与链接判定）、`presentation::{markdown, links}`；被 `transcript.rs`、`detail.rs`、`detail_doc.rs` 调用。

### `src/client/tui/dictionary.rs`

- **职责**：词条与笔记目录缓存：从 `R-dictionary.md` 与自己/房间笔记解析五前缀词条、按 `HASH_PREFIXES` 生成 `#` 补全候选，周期扫描磁盘（`SCAN_INTERVAL = 1s`）并合并 Hub 下发的词条表。
- **关键类型/函数/常量**：`DICTIONARY_FILE = "R-dictionary.md"`、`HASH_PREFIXES`、`Completion`/`NoteName`/`DictEntry`、`Dictionary`/`HubCatalog`；`parse_hub_item`/`parse_hub_table`。
- **上下游**：依赖 `state`、`rumi_core::protocol`；被 `completion.rs`、`markdown.rs`、`detail.rs`、`net_apply.rs` 调用。

### `src/client/tui/paint.rs`

- **职责**：绘制原语：宽度测量、按宽度换行（含悬挂缩进与链接行）、补白/截断、右对齐、侧栏组合、滚动条保留位与 `LinkedRow` 命中映射。
- **关键类型/函数/常量**：`PROMPT = "❯ "`、`SCROLLBAR_RESERVE = 2`；`scrollbar_always`、`wrap_spans`/`wrap_spans_hanging`/`wrap_spans_links_hanging`、`span_width`、`link_cells`、`pad_spans`、`push_side`、`align_right`、`fit`、`clip_spans`、`LinkedRow`。
- **上下游**：被 `transcript.rs`、`frame.rs`、`detail.rs`、`progress.rs`、`composer.rs`、`markdown.rs` 等所有绘制路径复用；依赖 `ratatui`。

### `src/client/tui/frame.rs`

- **职责**：一帧的布局与绘制：标题/顶部状态、转录、输入框、侧栏/详情面板、底栏提示与建议行；鼠标命中转事件（点击链接/卡/笔记/按钮、选区复制、滚轮）；文本选区高亮与跨帧状态。
- **关键类型/函数/常量**：`draw(frame, ui)`；`in_transcript`；`selected_text`/`selected_text_in`；`highlight_selection`/`highlight_selection_in`。
- **上下游**：依赖 `transcript`（布局/命中）、`state`（UiState）、`progress`、`composer`、`status`、`suggest`、`detail`（标题/面板）、`term_links`（点击打开）、`paint`。

### `src/client/tui/progress.rs`

- **职责**：底栏进度与在途状态：聚合前台/侧线/后台任务计数与忙闲提示，按卡状态过滤「安静」气泡，绘制右下进度条/旋转指示。
- **关键类型/函数/常量**：`State`、`TaskIndex<'a>`；`quiet`、`enabled`、`draw_status`。
- **上下游**：依赖 `state`、`transcript`（TaskIndex 来源）、`paint`、`status`；被 `frame.rs` 调用。

### `src/client/tui/status.rs`

- **职责**：底栏/提示栏文案与样式判定：快捷键提示（按面板/模态生成并带可点命中）、背景任务分类与计数、待决/异常状态着色、下一条提示与抑制提示。
- **关键类型/函数/常量**：`hint_with_hits`、`decision_style`、`classify_background_task`、`background_task_counts`、`shortcuts`。
- **上下游**：依赖 `state`、`transcript`（TaskIndex）、`paint`；被 `frame.rs`、`progress.rs` 调用。
- **底栏后台任务徽标**：固定三枚，中文词加空格加数字，只显示数量大于 0 的，顺序 `等你决定 N` → `需要看看 N` → `在办 N`；样式分别用 `decision_style`（金色加粗）、错误红加粗、summary 色。分类由 `classify_background_task` 统一给出：先排除 `chat` 来源、`done`／`accepted`／`cleared`、用户主动停止（`STOPPED`）与人工暂停（`paused`，由账本 `pause_req` 派生，既不算中断也不占徽标）；`await_owner` → 等你决定；否则受阻 → 需要看看（受阻）；异常信号（`status` 为 `error`／`failed`，或 `result` 含失联／进程已不在／客户端断线／未自动排队／`Rig loop 失败`／`ProviderResponseError`／`ORPHAN_NOTE`）或账本 doing 但已无活跃执行 → 需要看看（上次中断）；`inflight`/`running` 才是有活跃执行；挂着 `deferred` 且无活跃执行的卡是在等自动复查，不算中断、也不因旧 `ORPHAN_NOTE` 或失败/跳过步骤进需要看看；人工暂停的卡同样不算中断（`is_interrupted` 先让位于 `paused`）；步骤有失败/跳过（非等待自动复查）→ 需要看看（有一步没做成）；其余未结束 → 在办（具体排队中／正在做／会自动复查由详情和清单第二行说明）。`attention_reason` 给出需要看看的三类来源（受阻／有一步没做成／上次中断），`BackgroundTaskCounts` 存 decision／attention／active，计数与右侧清单严格相等。

### `src/client/tui/state.rs`

- **职责**：TUI 全部共享状态定义：气泡、待确认发送帧、在跑任务句柄、事件枚举 `Note`，以及聚合根 `UiState`（连接、输入与粘贴图片、任务池、待确认发送项、绘制标记、词典、hub 候选链等）；另提供单测空状态与行内链接环境开关。
- **关键类型/函数/常量**：`enum Kind{Human,Llm,Sys}`；`Bubble`（job_id/scope/peer/kind/from/text/details/status/phase/ts/tag 等）；`PendingSend`（留存原文＋来源清单 segments＋mention 边界，供重放校验）；`Inflight`（cancel watch、JobReq、gen、共享 RunLog）；`enum Note`（事件：Key/Keyboard/Clipboard/Boot/Srv/Down/JobIdle/SideIdle/VoiceIdle/Update）；`UiState`（name/session、peers/devices/agents/backends、bubbles、task_pool/packed_tasks、input/images/clipboard_dir/cursor、scroll/follow/toast、conn_error、pending_send/chat_epoch、queued/queued_items、login/host_name、limits/busy、want_join/want_reload/want_restart、详情与面板状态、词典与链接开关等）。
- **上下游**：依赖 `rumi_core::protocol`、`client::device`、`limits`、`agent::llm`（JobReq）与同目录的 `progress`/`detail`/`dictionary`/`run_log`；被全部 tui 模块引用。

### `src/client/tui/jobs_queue.rs`

- **职责**：TUI 侧待发队列与在途 job 的纯操作：入队/出队/取消/暂停/重放、按任务 id 过滤清理、重试用 `next_retry`、cron 过期跳过、跟进吸收与发停止。
- **关键类型/函数/常量**：`stop_job`、`cancel_queued`、`drop_cleared_work`、`cancel_if`、`reject_queue`、`park_job`、`suspend`、`mark_reissue`、`retain_replayable`、`next_retry`、`tracked`、`absorb_followup`、`enqueue`、`skip_stale_cron`。
- **上下游**：依赖 `state::{JobReq, Inflight}`、`rumi_core::protocol`；被 `jobs_run.rs`、`commands.rs`、`reconnect.rs` 调用。

### `src/client/tui/jobs_run.rs`

- **职责**：发起与泵送执行：把前台/侧线/后台/语音槽的 `JobReq` 变成线上 `Job` 帧（带 cwd、模型、工具面与心跳），管理后台并发上限、多 slot 协调、job 心跳与持有的 job 列表。
- **关键类型/函数/常量**：`RunnerLoc<'a>`、`JOB_HEARTBEAT_ACTION`；`background_count`/`background_room`、`pump_backgrounds`/`pump_job`、`start_job`/`start_side`/`start_voice`、`voice_job_key`、`held_job_ids`。
- **上下游**：依赖 `jobs_queue`、`state`、`agent::llm`（模型配置与工具面）、`client::execution`、`rumi_core::protocol::{Job, ClientMsg}`；被 `mod.rs` 事件循环调用。

### `src/client/tui/reconnect.rs`

- **职责**：断线重连与连接身份：启动时探测与入会、失败退避与升降级提示、按原因分类 down（Hub 未起/端口错/网络/被顶）并生成可读提示、把在途气泡标成断线态、连稳重置失败计数。
- **关键类型/函数/常量**：`spawn_boot`、`reset_fail_streak`、`backoff_ms`、`reconnect_toast`、`gave_up_toast`、`schedule_reconnect`、`read_why`、`HubIdentity`、`DownCause`、`snapshot_hub_identity`、`classify_down`、`down_line`、`mark_inflight_down`、`recovery_note`。
- **上下游**：依赖 `state`、`hub`、`net_apply`、`rumi_core::wire`；被 `mod.rs` 调用。

### `src/client/tui/detail.rs`

- **职责**：详情面板与任务/cron/笔记阅读视图：构建并绘制任务卡（目标、步骤、交付、回执、等你决定、复查信息；展示时隐藏 `RUMI_SELFCHECK`/`RUMI_CONCLUSION`/`RUMI_COMMIT` 协议块并避免详细经过复读结论，账本原文不改）、cron 详情（只讲触发与运行近况）与笔记正文；面板内导航/前进后退、点击动作分发（跳转卡/笔记、决定、继续/停止、改派入口、打开链接）；任务列表行的卡片摘要与状态标记。
- **关键类型/函数/常量**：`MIN_TOTAL_WIDTH = 64`、`Target`、`State`、`ActionKind`；`panel_width`、`open_note`/`open_cron`/`open_task`/`open_active_tasks`、`navigate_*`、`go_back`/`go_forward`、`carry_note`；`build_task_view`/`build_cron_view`（视图构建）、`strip_task_protocol`/`task_display_text`（展示层协议隐藏与结论去重）；`detail_doc` 渲染结果落到面板。
- **上下游**：依赖 `detail_doc`（笔记 Markdown 文档渲染）、`markdown`、`paint`、`dictionary`、`state`、`notes`、`transcript`、`rumi_core::protocol`、`ledger::task` 的线协议投影（只读 `Task`）。
- **任务清单**：点哪枚徽标只列对应桶。等你决定只列 `await_owner` 的卡；需要看看按「受阻」「有一步没做成」「上次中断」三组全部列出；在办只列无需额外关注的未结束卡（含挂 `deferred` 的等待卡，即使保留失败/跳过步骤），第二行写排队中／正在做／会自动复查。主状态只有「在办／等你决定／已结束」；第二行情况词只有「排队中／正在做／会自动复查／受阻／有一步没做成／上次中断」；账本 done 对外是已结束，未知原始状态不露英文，统一归在办。

### `src/client/tui/detail_doc.rs`

- **职责**：笔记文件的阅读视图渲染：剥离 frontmatter（标题/标签/链接）、生成目录（`TocEntry`）与带样式的行（`RenderedLine`/`RenderedDoc`），经 `markdown` 渲染正文并把词条链接变成可点文本。
- **关键类型/函数/常量**：`Frontmatter`、`TocEntry`、`RenderedLine`、`RenderedDoc`；`strip_frontmatter`、`render_note_doc`、`render_markdown_lines`。
- **上下游**：依赖 `markdown`、`paint`、`state`（词典/超链接检查）；被 `detail.rs` 调用。

### `src/client/tui/terminal.rs`

- **职责**：终端能力探测与键盘增强：判断终端是否支持 mouse/键盘增强/本地粘贴、是否前台终端（用于外部链接打开的安全门）、`RawTerm` 资源包装与键盘探针线程。
- **关键类型/函数/常量**：`mouse_enabled`、`command_down`、`local_paste_enabled`、`v_key_down`、`frontmost_terminal`、`RawTerm`、`spawn_keyboard_probe`。
- **上下游**：依赖 `crossterm`、`std::process`；被 `mod.rs`（启动/退出清理）、`input.rs`（粘贴与快捷键判定）、`term_links.rs` 调用。

### `src/client/tui/attachments.rs`

- **职责**：输入框附件标签的原语：识别/解析文件路径与图片标签（`Tag`）、转义与显示宽度换算、光标在标签边界上的吸附/步进/擦除、展开选区到完整标签。
- **关键类型/函数/常量**：`Tag`；`attachment_like`、`tags`、`clipboard_tags`、`starts_with_tag*`、`snap_cursor`、`display`、`step`、`glued_at`、`erase`、`expand`。
- **上下游**：依赖 `input::byte_at`、`state`；被 `input.rs`、`composer.rs`、`outbound.rs` 调用。

### `src/client/tui/suggest.rs`

- **职责**：输入框下方的上下文建议行（命令/笔记/提及候选或提示），按当前输入与面板选择生成可点提示行。
- **关键类型/函数/常量**：`lines(ui, width)`。
- **上下游**：依赖 `completion`、`state`、`paint`、`status`；被 `frame.rs` 调用。

### `src/client/tui/agents.rs`

- **职责**：执行器/设备名小工具：本机机器名（macOS `scutil --get ComputerName` 等）、外部命令裁剪、名字清洗与在场提示文案。
- **关键类型/函数/常量**：`machine_name`、`cmd_trim`、`sanitize_name`、`presence_hint`。
- **上下游**：依赖 `state`；被 `completion.rs`、`input.rs`、`net_apply.rs` 调用。

### `src/client/tui/mentions.rs`

- **职责**：@提及解析与改写：按房间在册执行器/设备名单判断 `@名字` 的路由（人/房间/执行器），生成提及注入与改写后的正文。
- **关键类型/函数/常量**：`AgentRoute`；`agent_route`、`executor_names`、`find_mention`。
- **上下游**：依赖 `state`（房间与执行器名单）、`rumi_core::protocol`；被 `outbound.rs`、`input.rs`、`transcript.rs` 调用。

### `src/client/tui/clipboard.rs`

- **职责**：剪贴板读写：文本与图片（`arboard`）、PNG 编码与落盘到数据目录下的附件目录，供粘贴入输入框。
- **关键类型/函数/常量**：`Content`；`dir(data)`、`save(dir, png)`、`has_text`、`read`、`encode_png`。
- **上下游**：依赖 `arboard`、`image`；被 `input.rs`、`attachments.rs` 调用。
- **贴图可靠入口**：`Ctrl+V` 直接走剪贴板读图；`/paste` 由命令层主动读剪贴板，不依赖 HID/辅助功能权限；底栏空闲提示 `ctrl+v 贴图`。Apple Terminal 的 `Cmd+V` 纯图片仍由 `LocalPaste` 每 20ms 采样兜底：V 与 Command 分两拍到达也要在同一次按住内触发一次，原生粘贴事件已接管或剪贴板有文字时不重复贴。

### `src/client/tui/composer.rs`

- **职责**：输入框的多行渲染：限制最大可视行数（`INPUT_MAX_ROWS = 6`）、把输入内容折成带高亮/占位符/标签样式的行，计算光标列与屏幕坐标。
- **关键类型/函数/常量**：`INPUT_MAX_ROWS`；`cursor_offset(ui, cols)`、`lines(ui, cols)`。
- **上下游**：依赖 `state`、`attachments`、`paint`；被 `frame.rs` 调用。

### `src/client/tui/outbound.rs`

- **职责**：发出前组装与本地回执：把输入文本拆成来源段（用户输入/笔记引用/提及改写/图片附言）组成 `Say`/`Ask` 载荷、生成本地通知/拒绝气泡、校验待确认发送项可重放。
- **关键类型/函数/常量**：`CH_INPUT`/`CH_NOTE`/`CH_MENTION`/`CH_IMAGE`；`Segment`、`Payload`、`Intent<'a>`；`say_segments`/`compose_say`、`ask_segments`、`notice`、`reject`、`replay_check`。
- **上下游**：依赖 `state`、`attachments`、`mentions`、`rumi_core::protocol::{ClientMsg, Scope}`；被 `input.rs`、`commands.rs`、`net_apply.rs`（发送重放）调用。

### `src/client/tui/activity.rs`

- **职责**：提交/回执跟踪：把用户发出的消息记为待确认提交（`Submission`），收到 Hub 的 ack/历史回显后转正、超时或丢失时清理/重放，保证乐观气泡与 Hub 历史不重复。
- **关键类型/函数/常量**：`Submission`；`message_id`、`sending`、`acknowledged`、`forget_submission`、`sync_submission`、`settle_submission`、`active_submission_job`、`submission_job`。
- **上下游**：依赖 `state`、`rumi_core::protocol`；被 `net_apply.rs`、`commands.rs`、`mod.rs` 调用。

### `src/client/tui/hub.rs`

- **职责**：`/hub` 命令：列出最近连过的 Hub 服务器与候选链并探测端口、按编号/地址切换、记录最近连接、切换后清缓存并重连。
- **关键类型/函数/常量**：`HubSwitch`、`Reach`、`HubPeek`；`available_servers`、`report`、`peek_targets`、`probe_port`、`start_peek`、`command`、`remember_connected`、`parse_target`、`candidate_for`、`after_switch`、`clear_cache`。
- **上下游**：依赖 `state`、`client::device::hub_config`（候选与口令选源）、`reconnect`；被 `commands.rs` 与 `mod.rs` 调用。
