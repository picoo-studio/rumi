# rumi

A multi-client chat room. One machine runs the hub. Desktop clients can attach a local Copilot and own the workspace. Other clients only chat.

The wire format and the chat TCP client live in `rumi-core`. The `rumi` binary (hub and TUI) uses that crate.

Workbench features are split by file ownership. HTTP ingress listens when `--http-port` is greater than 0. Tool approvals follow the permissions allowlist below. The matrix and merge order are in [docs/workbench.md](docs/workbench.md).

## Context the agent sees

Each room or DM job gets a bounded pack with labeled sections, not the archive dumped in whole. Budgets live in `src/prompt.rs`.

`rumi-bot` unifies the former `@rumi` and `@copilot` entry points and is
automatically mounted on the active editing workspace. Both old names remain
routing aliases; completion and the mount table use `rumi-bot`. Bare room
messages use it too. All three names share the same two-turn execution pool.
Authorized jobs use the normal tool-enabled Copilot prompt directly: no
EDIT/CHAT classifier, editor-only scope, or separate text-only chat mode.
Editing grants and `permissions.json` still apply. A completed answer is
published once, without a second copy as a system notice.
Identity prompts tell agents not to prefix or sign replies with their names;
the interface already displays the sender.

### 任务报告

任务实际开始时在人名旁显示单行进度（排队时不假报开工）：
只显示当前正在做的事情（例如「检索 · templates」）；过长截断，不换行、不提示下一步。
`@`、`rumi send`、HTTP（含闭环）共用这条进度通道。面对面请求不再生成
`从 X 收到：开始处理：…`；`从 X 收到：…` 仅保留给 HTTP、send、agent 交接等外部来源通知。
工具阶段用 `Prog::Thinking` 更新当前动作，模型通过 `Prog::Note` 更新当前阶段或卡点；
后续工具事件覆盖当前状态。过程覆盖同一处理区，不追加会话，不做定时心跳。
读取/修改显示安全文件名，检索显示安全关键词，命令只显示已识别的程序/子命令，
其他工具显示工具名；不回显完整命令、绝对路径、描述、输出或隐藏推理。
无法安全提取关键词时保留动作类别，不猜测、不泄露敏感参数。
终稿替换处理区，每个 Job 单独成条，不再把同一 agent 的多个任务总结合成一段。
终态仍发送完整回答一次，工具任务附 `Changes：路径；验证：结果` 一行；
只有关联 `toolCallId` 且明确成功的文件工具写入才计入路径，
检查/测试命令必须有退出码才能确认结果，退出 0 不等于「全部测试通过」。
摘要最多列 6 个安全相对路径和 6 项验证结果。补丁完成事件提供的 `fileEdits` 也计入；
工作目录内的绝对路径转为相对路径，目录外路径及敏感路径不展示，允许 `.github/` 技能路径。
识别 Cargo 检查/测试、Node 语法检查和 npm 检查/测试命令，支持简单的 `cd 目录 &&` 前缀。
未提供结构化路径的 Shell 间接写入、未识别的检查命令不自动推断，验收由模型在终稿如实补充；
未观测到时明确写「未记录」，不冒充无改动或已验证。
闭环控制行保持在最后，验收、继续、交接和卡点沿用原有 Job。
仅终稿和来源通知留在现有 `hist.json` / `log/chat`；过程仍留在运行留档中，不进入聊天历史。
桌面与 Android 都使用单行提示；私信沿用隔离路由，不向房间泄露任务。
框架会给旧数据目录的描述补充同一报告契约，无须覆盖现有角色文件。

协议依据：本机 Copilot CLI **1.0.105**（2026-10-29）实际 `-p --output-format json`：
`tool.execution_start` 提供 `toolCallId/toolName/arguments`，
`tool.execution_complete` 提供同一 ID、`success`，shell 另有 `shellExecution.exitCode`；
待办 SQL 也是这一组工具事件，不是假定存在 `todo.*`。
子代理沿用 `task/read_agent/write_agent` 的工具操作，不把派发成功冒充代理完成；
代理内的实际状态与阶段结论由模型的公开说明报告。未核实的专用事件一律不解析。
`assistant.message` 进度说明仍需后续工具确认会继续工作；草稿、推理、shell 输出不进入会话。

完整长任务链路（需 Node.js，无付费模型、不影响当前服务）：

```sh
cargo test --lib tui::reporting_tests
cargo test --lib copilot::tests
cargo test --workspace milestone
```

这些集成测试启动独立端口的 hub 和项目内假 Copilot 进程，实际经过 headless RPC、
`drive`、`ClientMsg::Prog`、TCP 房间；同一长任务覆盖 @ 路由、真实 send 入口和 HTTP loop。
假进程读取输入、写入 `result.js`、实际运行 `node --check`；
收到真实进度与后续计划后才放行终态，校验完整多行结果、真实 Changes、过程与历史隔离。
另覆盖短闲聊、快速工具任务和长私信不外泄。测试文件在项目内自动清理，不影响当前服务。

### 卡点选择

技术障碍先排查并尝试替代路径；已有授权且范围内的修复、已挂载 agent 交接不重复询问。
确需人决定时，先说明具体卡点与取舍，再依据已有信息给出 2–3 个编号方案，
标明推荐及依据，每项包含执行者、动作、代价或风险和验收方式；仅有一条可行路径时不凑数。
用户可回复编号或填写其他方案。编号上下文不明确时先回查记录，不猜测、不把推荐当授权，
收到选择后仍须完成原任务验收。缺必要信息则问具体缺项，不编造候选方案。
这是参考 Copilot CLI 选择式问询的**聊天交互**，尚未接入原生 `ask_user` 或方向键选择菜单。
契约由框架给所有 agent 的房间、私信任务补充，已有自定义 `LOOP` 和旧角色文件同样生效，
不覆盖职责文件；代码更新需运行实例重载后生效。

Its description is `agents/rumi.md` in the data directory (`~/.rumi` by default).
The repository's [agents/rumi.md](agents/rumi.md) seeds that file on first start;
existing descriptions are never overwritten. Edit the data-directory file to
change the next job without rebuilding. Its `ROOM_TOOLS`,
`ROOM_ONLY`, `STEER`, and `CONTEXT` sections hold the
behavior prompts; code only selects modes and assembles context. Templates use
`{asker}` and `{prior}` where applicable. Missing or empty required
sections fail the job explicitly. A legacy nonempty `intent.txt` is migrated
into `INTENT` when the description is first created; later changes belong in
`agents/rumi.md`, not `intent.txt`. The filename is retained for compatibility.
`ROOM_TOOLS`, `ROOM_ONLY`, `STEER`, and `CONTEXT` drive `rumi-bot`; old
`RUMI_CHAT` and `CLASSIFY` sections in existing files are ignored.
`DISPATCH` holds rumi-bot's collaboration policy: decide whether to answer or
explicitly hand off, avoid duplicate full answers, and keep responding to follow-up
questions. Older descriptions without this section use the built-in policy;
custom descriptions are not overwritten. The Rust hub routes explicit requests
and handoffs; it does not wake multiple agents to compete on a new message.

Included on every such prompt:

- **身份** — role text (tools or chat-only). Room and DM prompts also name the channel.
- **房间最近** — settled lines already attached to the job, at most 8, each clipped. This is the room as workbench memory. After `/clear` the hub attaches none, and this section is left out. `log/chat` is not read back to fill it.
- **上一轮** — one line from the previous archived turn (who, and a short ask). Not the turn file, and not a path list.

`/compact` compresses the current room or DM context using the initiating desktop's
model, without tools. It drops irrelevant small talk, normalizes and groups tasks
with matching goals, scope, and acceptance criteria, then produces a summary
without a fixed length limit, compression deadline, or strict JSON requirement.
The summary is injected without clipping. Pending work, distinct states,
constraints, decisions, and verification evidence take priority. Grouping changes only the summary, not
the actual task records. Chat display and archives remain unchanged.

The summary replaces covered history in subsequent prompts, alongside up to eight
new settled lines. Automatic previous-turn summaries are suppressed; explicitly
requesting logs still works. Summaries persist in `hist.json`, separately for the
room and each DM. New messages during compression remain outside the snapshot;
failed compression leaves the old context intact. `/clear` also drops that
column's summary and invalidates pending compression.

Included only when the user message contains 日志, 上一轮, or 留档:

- **上一轮摘录** — head and tail of that previous turn, clipped, with a reminder not to write out secrets.

Not pasted in: the whole of `log/chat`, older turns, and full run events. Those stay on disk under `log/`. The steer prompt stays a two-line judgment and does not use this pack.

Turn files use `log/t/<20-digit Unix milliseconds>-<job-id>`, so filename
sorting follows time and simultaneous jobs do not collide. Reopening a job
appends to its original file. Existing ID-only files remain readable and are
not renamed; `log/chat`, `log/index`, and `log/jobs` keep their names.

A mounted agent with `--context` also gets that file as a **角色** section in front of its own prompts. The room, `/agent` listing, and the turn log record the path (or “有上下文”), not the file body.

A frame is a 4-byte little-endian length prefix plus one JSON object tagged with `t` (`ClientMsg`, `ServerMsg`, `Hist`, `Phase`, `Scope`).

## Custom tools

Local tools are registered in `src/tools/` and advertised on `session.create` (`tools`). The Copilot CLI stays unchanged. When it asks the client to run a tool (`external_tool.requested`, or the older `tool.call`), rumi runs the registered handler and answers with `session.tools.handlePendingToolCall` (v2: the `tool.call` result).

`rumi_echo` is the demo. It takes a string argument `text` and returns that string. GitHub, Teambition, and DingTalk bridges register on this same hook later; they are not in this tree.

Every call goes through `PermissionPolicy` (`src/perm.rs`): the data directory's `permissions.json`, the same allowlist as Copilot tool approvals. No file means allow-all. A name or wildcard in `allow` (for example `rumi_echo` or `rumi_*`) is what puts that tool on `session.create`.

### Add a tool

1. Add `src/tools/<name>.rs` with a type that implements `Tool`: `name`, `description`, a JSON Schema `parameters`, and `call`.
2. In `src/tools/mod.rs`, add `mod <name>;` and `reg.register(...);` inside `builtin()`.
3. Name it `rumi_<name>` so it does not collide with a Copilot built-in. Only ASCII letters, digits, `_`, and `-`; a `.` fails `session.create`.
4. Run `cargo test --workspace`. Cover `call`, and the `external_tool.requested` path when the arguments are easy to get wrong.

`call` runs on the client when the model invokes the tool. Keep it short; `rumi_echo` is the pattern (read arguments, return a string or an error). `builtin()` is the only registration list. A tool the current policy does not `allow` is omitted from `session.create` and is not executed.

## Desktop

```sh
cargo build --release
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret
```

On the Mac that should run Copilot and apply edits, join with `--edit` (the default):

```sh
rumi --host 127.0.0.1 --port 8787 --token secret --edit
```

In the TUI, `/reload` restarts the local hub and the current TUI using the
installed binary, without compiling. It preserves the hub's bind address,
TCP/HTTP ports, token, and data directory, and the TUI's command-line options.
Other clients disconnect and reconnect; running jobs are interrupted.
Remote hubs are not restarted. `/restart` restarts only the current TUI;
`/update` builds before restarting it. `/reload` is also available in Tab
completion and `/help`.

`rumi send` does not join the room. It posts one system line and starts a job on an online agent. The default source is `Grok Bot` (`--from`); that label is not a peer. The room shows `从 Grok Bot 收到：…` (long text is truncated; the job keeps the full task). The dispatcher never appears in presence and never writes enter/leave.

By default the dispatch stays in a closed loop (`--no-loop` turns it off, `--loop-max N` caps the chain, default 4). After each Copilot turn the hub reads a `RUMI_LOOP` decision and either continues the same chain, hands the task to another mounted agent, accepts it, or stops with a blocker. `rumi send` waits for accept, handoff, or blocked instead of the first `done`.

### Several named agents

One room stays the entry. Work fans out by agent name: `@coder` in the room, or `rumi send --to coder`. Each name is its own `copilot` process on the desktop that mounted it.

An agent's completed room reply beginning with `@name` also sends the remaining
text as a job to that agent. The original reply stays in the room; the new job
uses the speaking agent's name as its source. Only the leading address routes:
mentions inside prose, streaming updates, errors, and DMs do not. Relays do not
grant editing permission. An unavailable mounted target or a repeated agent in the same
relay chain produces a room notice instead of silently dropping work or looping.

Inside the TUI on that machine:

```text
/agent coder
/agent scribe
/agent max-restaurant --cwd ~/Documents/GitHub/max-restaurant --context ~/.rumi/agents/max-restaurant.md
/agent
```

`--cwd` and `--context` are optional. `~` expands to the home directory. The directory must exist and be a folder; the context path must be an existing file. Both are stored on the mount in `agents.json` and survive disconnect and a hub restart. An old row with only `name` and `owner` (such as `max-bridge`) keeps working. Omitting the flags on a later `/agent name` does not clear a saved place.

The copilot process for that name starts in `--cwd` (session `workingDirectory` is the same path). The context file is prepended to that agent's prompts only. `/agent` with no name lists the directory and whether a context file is set. The file body is not written into the room.

`/agent` with no name lists every backend:

| 状态 | 含义 |
| --- | --- |
| 就绪 | The process is up. `@name` and Assign land on it. |
| 在线 | The owner is connected. The process is still starting, or it has exited and will be started for the next task. Work still routes to that machine. |
| 已挂 | The name is saved in `agents.json`, but the owner is away. `@name` and Assign do not run. |

Mounts survive disconnect and a hub restart. A name counts only when `agents.json` has that `{name, owner}` row and `agents/{name}.md` has a body. The markdown is the duty and is sent with the job. Missing either side is not that agent; the json row is still the mount. `/agent -coder` removes one. Saying “建一个叫 coder 的 agent” to rumi mounts it the same way. Up to 8 names per client.

rumi-bot also has a mount row and description and appears in `/agent`. Its mount
follows the editing workspace automatically; it cannot be manually mounted or
removed and does not consume one of the eight custom-agent slots. It keeps the
workspace's existing two-turn execution pool and editing
permissions. Existing `rumi` mount rows migrate to `rumi-bot`.
`rumi send --to rumi-bot` (also `--to rumi` or `--to copilot`) uses that same pool, not a separate plain-chat
backend. The hub sends its description with each rumi job, so remote execution
uses the hub's current description too. The automatic alias is not an extra
choice for untargeted dispatch when other runners are available.

A dead process is noticed without waiting on the next stdout EOF. The next task starts a fresh process for that name only. Warming several names at reconnect does not queue them behind one shared lock.

`rumi send` with no `--to` uses the names that can take a job. A saved name whose owner is away is left out while another backend is up. If the only listed name is away, the hub answers that the owner is away.

```sh
rumi send --to mac "修一下登录"
```

### HTTP

`rumi serve --http-port 8788` listens on **127.0.0.1:8788** only. `POST /assign` opens a silent hub client and sends `Assign`, the same path as `rumi send`: one system line `从 HTTP 收到：…`, the full task on the job, and no dispatcher enter or leave.

```sh
curl -sS -H 'Authorization: Bearer secret' \
  -H 'Content-Type: application/json' \
  -d '{"text":"修一下登录","runner":"mac"}' \
  http://127.0.0.1:8788/assign
```

`X-Rumi-Token: secret` and `?token=secret` are accepted too. The token is the hub `--token`. If that token is empty, the HTTP routes do not require one.

`from` defaults to `HTTP`. `runner` picks the agent. `to` is a DM peer instead of the room. `wait` defaults to false and returns **202** (`status: accepted`) with `job_id` when the runner has already reported progress. `{"wait":true}` blocks until the job is done (**200**, `status: done`), failed (**409**), or the 600s timeout (**504**). `{"loop":true}` keeps waiting through continue turns until the chain is accepted, handed off, or blocked. Errors are Chinese JSON (`error`).

`POST /webhook` maps `text`, `message`, `content`, a JSON string, or plain text into the same dispatch. Omitted `from` is `Webhook`.

## Jobs

`rumi jobs` lists recent dispatches from the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`). `rumi jobs ID` shows one job. `rumi log` is the same command.

The hub appends a snapshot to `log/jobs` when a job is queued, starts, finishes, or is cleared. `log/chat` and `hist.json` are left as they are. `hist.json` only keeps the latest room and DM lines and does not store the task text on the job, so the index is the record you query. A finished job that predates the index still shows up when `hist.json` has its progress entry.

```sh
rumi jobs
rumi jobs --limit 5
rumi jobs 19a3c-1
rumi jobs --data ~/.rumi
```

Each row is the id, from, runner, kind, phase (`queued`, `inflight`, `done`, `error`, `cleared`, and for the loop `continue`, `handoff`, `accepted`, `blocked`), a short snippet of the task, and created/updated timestamps. The id may be a unique prefix. `rumi jobs ID` also prints the stored task and result, plus the parent id and iteration when the job is part of a chain.

A finished Copilot turn is not acceptance. The built-in prompt asks for one machine-readable line:

```text
RUMI_LOOP {"decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
```

The hub appends the next stage to `log/jobs`. `continue` opens another job on the same chain. `handoff` opens a job on another mounted agent and posts `从 X 收到：…`. `accepted` closes the chain. `blocked` stops and tells the room why. With the loop enabled, a failure or an answer that still looks unfinished continues until the cap, then blocks. Room `@` jobs use the same review. HTTP assign stays one shot unless the body sets `"loop": true` or the answer itself carries a decision. `rumi send` enables the loop unless `--no-loop` is set.

Automatic continuations keep the original goal separately from the current step,
including across handoffs, instead of nesting earlier continuation prompts.
A `continue` decision may include
`"checkpoint":{"verified":["..."],"pending":["..."],"evidence":["..."]}`.
The next turn receives these bounded progress sections (up to six entries of
240 characters each) and the next step; agents without a checkpoint retain the
bounded previous-result excerpt. Checkpoints do not grant authorization or
replace acceptance against the original goal.

Jobs also show a `task` kind for work that needs delivery and acceptance.
An agent can mark it with `"kind":"task"` in its `RUMI_LOOP` object;
continue, handoff, and blocked decisions mark it automatically. Ordinary
accepted questions are not added to the pending task list.

Bare desktop room input goes to rumi-bot; `@agent` goes directly to that agent.
Both receive the original sender's room task state and available agents. The model
links a follow-up by adding an exact `"task_id":"..."` to its `RUMI_LOOP` object;
the hub validates ownership and scope instead of picking the newest task.
Ambiguous updates require clarification. Other agents are not automatically awakened.
For blocked tasks, the stored result keeps both the latest blocker and the preceding
answer, including numbered choices, within the existing result budget. A short
blocked snapshot no longer replaces those choices; older append-only records also
benefit when read, without rewriting the archive.
Status-only questions about an already queued or running worker finish as ordinary
answers, without linking or accepting that task. The worker keeps running and its
result returns as an event; observers should not spend continuation rounds polling it.

An agent's task result returns to rumi-bot as a targeted, persisted event. Rumi's
`DISPATCH` and `REVIEW` policies decide whether to continue, hand off, clarify, or
accept against the original goal. It can dispatch the same agent again on a new
round. Results are data, not new user instructions or authorization. A review
with only a `done` decision is silent, avoiding a second copy of the agent's answer.
Ordinary questions and DMs do not trigger result reviews.
Pending events survive disconnection and hub restart, resume when rumi is online,
and are removed by room `/clear`; completed reviews are not replayed.
Loop-enabled CLI/HTTP dispatches retain their existing unfinished-task lookup;
one-shot dispatches and DMs retain their existing behavior.
Clearing the room also marks its pending tasks as cleared, so later messages
cannot silently restore a cleared conversation. Private task records are unchanged.

```
id  来源  runner  类型  阶段  时间  摘要
19a3c-1  Grok Bot  mac  task  accepted  10-26 15:04  修一下登录
```

### Paste images

Copy an image or screenshot to the system clipboard, focus the TUI input, and press
**Ctrl+V**. Press **Enter** to send it to the model, optionally with a question.
You can paste multiple images before sending. There is no image preview: the
input only shows the pending image count. With an empty text input, **Backspace**
removes the last image. Ctrl+V also pastes ordinary clipboard text.

Image messages follow the usual routing: the room defaults to `@rumi-bot`;
`@rumi` and `@copilot` are aliases, `@name` selects another agent, and a DM sends the images to the peer's
model. An image without a question asks the model to describe its contents.
The selected model must support image input.

On macOS, **Cmd+V** also works when the terminal forwards the key or sends a
bracketed paste event. An empty paste event triggers a system clipboard read,
so a screenshot can be attached even when the terminal supplies no text.
If your terminal sends neither a key nor a paste event for clipboard images,
map Cmd+V to send Ctrl+V (byte `0x16`). For example, in iTerm2, add a Cmd+V key
mapping with **Send Hex Codes** set to `0x16`.

Clipboard images are encoded as PNG. Each message can contain up to **10 MiB**
of PNG data in total; oversized images are rejected with an explicit message.
Image data is sent as Copilot `blob` attachments only to the executing desktop,
not broadcast to the room or saved in chat history. History contains the text and
image count, so old images cannot be reopened or reattached from history.
Images use the existing plain TCP connection; use a trusted network.

Upgrade the hub and executing desktop together for image support. The protocol's
frame limit is now **16 MiB** to allow for Base64 encoding and message metadata;
text-only message formats remain unchanged.

## Tool permissions

The desktop answers every Copilot tool approval (`permission.request` and `permission.requested`). There is no `--allow-all` on the Copilot process.

With no `permissions.json`, rumi still approves each request once (`approve-once`), which is the previous behavior. To keep an always-on desktop from running every tool, put an allowlist in the data directory (`~/.rumi`, or `--data` / `RUMI_DATA`):

```json
{
  "allow": ["read", "view", "grep", "shell"]
}
```

The file is read again on each request. Delete it to go back to allow-all.

Rules:

- Names are case-insensitive. `*` is a wildcard (`mcp/*`, `mcp/github/*`, `*`).
- A missing file allows every tool. `"allow": []` denies every tool.
- A file that is empty, not JSON, or the wrong shape denies every tool until it is fixed. A typo does not fall open.
- Matching uses the permission kind and the tool name. Kinds are `shell`, `write`, `read`, `mcp`, `url`, `memory`, `custom-tool`, and `hook`.
- These names are the same gate: `shell` and `bash`; `write` and `edit`; `read` and `view`.
- `shell` or `bash` allows every command. The file does not look at the command text.
- MCP tools also match `server/tool` and `mcp/server/tool`.

A denial is sent straight back to Copilot as `reject` with a Chinese reason, and the job ends with that reason instead of waiting on the approval. The room and `rumi send` show the same line, and it is appended to `error.log`. For example: `已拒绝 shell：不在 permissions.json 允许名单里`. A broken file says `permissions.json 读不了`.

## Phone

A Pixel (or any Android phone) on the same LAN can join as chat-only: `agent = false`, `editor = false`. It does not run Copilot. See [mobile/android/README.md](mobile/android/README.md).

The installable APK is built by the **Android APK** GitHub Actions workflow. After a green run, download it from that run’s **Artifacts** section (`rumi-apk` → `rumi.apk`). Details, including how to add `SIGNING_*` secrets, are in the Android README.

## Several devices

The same name can be online more than once. `Join` takes an optional `device` label (`MacBook`, `Pixel`) and `client_kind` (`desktop`, `phone`, or omitted for unknown). Presence shows those as 桌面, 手机, or 未知. The desktop client sends `desktop` and stores the label in the data directory (`device`, next to the chat log). `Join::chat` in `rumi-core` is a phone; set `device` to something stable.

A reconnect with the same name and the same label replaces the old socket. The room does not get a second "进入", and dispatch still targets that name. A different label is a second live client. An empty label cannot be matched, so another join of that name is still rejected with 名字已被占用. The label is a display hint, not a login: deleting the file or changing it looks like a new device, and it does not prove who is connecting. `rumi send` ignores the fields and stays out of presence. Jobs still run on the seat that joined with `agent` (the desktop that holds the name, or another agent device of that person).
