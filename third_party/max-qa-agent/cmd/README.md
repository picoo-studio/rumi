# Session server

Copy the example configuration on first use, edit it, then start the
HTTP/WebSocket server from the repository root:

```sh
cp config.example.json config.json
go run ./cmd
```

The example contains placeholders: set your own model, API endpoint and API key
before chatting. Local `config.json`, the default `data/` runtime directory and
per-session data under `test/session_*/` are excluded from Git by the root
`.gitignore`. Review test reports and screenshots for business data before
sharing them. Do not commit credentials. The example enables only the bundled
Android MCP; configure any additional MCP servers locally.

Or specify a different configuration file:

```sh
go run ./cmd -config /path/to/config.json
```

Open `http://127.0.0.1:8080/` to use the embedded
[GUI](../gui/index.html).

The local Android MCP launcher scripts (`android-mcp` and `android-mcp.cmd`),
platform binaries (`android-mcp-<os>-<arch>[.exe]` for `darwin`, `linux` and
`windows` on `arm64` and `amd64`), and archival helper APK are kept under
`tools/android-mcp/`. Explicit command paths are resolved relative to the
configuration file; when a matching `<stem>-<GOOS>-<GOARCH>[.exe]` binary exists
alongside the configured path, the Go host selects it directly. The current
executable uses `-output-dir ${SESSION_DIR}` (plus optional `-state-dir` and
`-adb`) and bundles its helper internally; legacy `-apk`/`-data-dir` arguments
are unsupported.

The root page is a session center with a centered, single-column session list
and search. The “新建” button opens a modal to create a named session; cancelling
or pressing Escape dismisses it without creating anything. It does not create or
select a default session automatically. Only creating or selecting a session
opens its workspace at `/workspace?session={id}`. Closed sessions are resumed on selection;
refreshing a workspace preserves the selected ID. Clicking the top-left logo
returns to the session center without closing or cancelling its execution.
Each session keeps independent files, history, drafts and open tabs.
Each list item has a delete action with a confirmation dialog. Deletion permanently
removes the session, history, environment and files, disconnects its sockets, and
clears its cached drafts/tabs in the current browser. Running sessions cannot be
deleted; the API enforces this even if the displayed state is stale.
The session center ([index.html](../gui/index.html),
[sessions.mjs](../gui/sessions.mjs)) and workspace
([workspace.html](../gui/workspace.html), [workspace.mjs](../gui/workspace.mjs))
are separate documents and page modules. They share styles and common helpers.
Opening `/workspace` without a session returns to the session center;
old `/?session={id}` links redirect to the workspace route.
Sharing, publishing and account controls are not provided.
The GUI connects to the real APIs for:

- File upload progress and overwrite-waiting messages appear in the file
  sidebar, alongside rename/delete progress. They clear when the operation
  finishes or fails. The chat header only describes chat execution/connection
  state; environment save progress stays in its own dialog.
- The file sidebar shows the total number of regular files throughout the
  workspace, including hidden files and files inside collapsed directories.
  Directories and symbolic links are excluded. Expanding, collapsing and
  searching do not change this total. Uploads, deletions and filesystem
  notifications refresh it without fetching every directory into the browser.
- The toolbar's chart button opens the `dev` module's Context Lens log viewer
  in a new tab at `/dev/`. It shares the session server's configured data
  directory and port; no extra process or configuration is needed. The viewer
  and its APIs remain read-only and separate from the session APIs.
- Streaming chat using the first configured model, tool-call details and committed history.
  Assistant message bodies and Markdown file previews support headings, nested
  ordered/unordered lists, task lists, tables, blockquotes, emphasis, links,
  fenced code and horizontal rules. Streaming and restored history use the same
  renderer. User messages and tool output remain literal text.
  Raw HTML is escaped, links allow only HTTP(S), mailto and fragment URLs, and
  images appear as links rather than automatically fetching remote content.
  The pinned MIT-licensed Marked browser module and its license are embedded
  locally; no CDN or Node runtime is needed to serve the GUI. To regenerate
  these assets from `gui/package-lock.json`, run `npm --prefix gui ci`
  and `npm --prefix gui run vendor`, then rebuild the Go server.
  Expanded tool-call details stay open across streaming updates and history
  refreshes, including the transition from a live reply to saved history.
  Each call can be collapsed independently by clicking its summary.
  Chat rows and native tool-detail elements are updated incrementally; unchanged
  history is validated with ETags instead of repeatedly downloading/parsing it.
  Streaming chunks are coalesced into 16 ms render batches without dropping
  content. The processing indicator stays connected during streaming and history
  replacement so its dot animations do not restart. A light trail using a
  gradient of the theme's two accent colors follows the entire chat panel border
  (header, messages and composer) while processing, including running sessions
  recovered after a page refresh. It stays fixed while messages scroll and does
  not intercept clicks. Reduced-motion preferences show a static border instead.
  Folder toggles update immediately, reuse loaded directory contents
  and existing rows, and deduplicate pending loads. Filesystem refreshes
  invalidate collapsed-directory caches so reopening still sees updated files.
  Enter sends a message; while a turn is running, Enter adds it to a
  sessionStorage-backed queue (up to 20 messages) that dispatches in order.
  The stop control cancels the active model request and context-aware tool
  calls, and clears that tab's queued messages. Shift+Enter inserts a newline.
  IME composition confirmation and held/repeating Enter keys do not submit
  messages.
- The workspace toolbar's environment dialog lists current session variable
  names, with per-row “编辑” and “带入聊天” actions. “新增” and “编辑” open
  a separate modal; the management list never shows variable values.
  Existing names are read-only; duplicate additions, reserved keys, empty values
  and NUL characters are rejected. Values preserve whitespace and multiline
  content, are shown only in the editor and are not saved to browser
  storage. Closing clears the editor and returns to the list. Saving applies immediately and persists
  through the existing environment API; execution or filesystem mutations block
  saves. Errors keep the editor and draft intact for retry. Deletion and
  renaming variable keys are not provided.
  The list scrolls independently with fixed header/footer actions and adapts to
  narrow screens. “带入聊天” adds a removable `${NAME}` reference chip alongside
  file/folder references without changing the chat input or its selection.
  The list stays open to select multiple variables; duplicate references are
  disabled. Nothing is sent automatically. Only names are sent in the request;
  symbolic references appear separately in chat/history, never actual values.
  Existing core substitution resolves references in tool arguments without a
  core API change. File, folder and environment references share the existing
  limit of 20 references per message.
- Read-only file browsing, nested filename search, source/Markdown/image and
  sandboxed static HTML previews, tab management and automatic refresh. Files are
  displayed automatically by type, without a preview/source toggle. The file
  tree scrolls vertically and horizontally, keeping long names and deeply
  nested paths readable without truncation.
  File previews read raw response bytes regardless of MIME type, so JSON files
  retain their original formatting and can be viewed even when not valid JSON.
  Only API metadata responses are automatically JSON-decoded.
- Right-click a file-tree item (including search results), or press Shift+F10
  on a focused item, to open “删除 / 重命名 / 添加到会话”. Files and folders can be
  added to chat. Folders are directory-path references (shown with a trailing
  slash), not recursively expanded file lists; the assistant browses them with
  its tools as needed, including empty directories. Previewing does not attach
  an item. Explicit references appear as removable chips, are deduplicated and
  share a limit of 20 references with environment variables.
  Rename changes only the item's name in its existing parent directory. It
  updates descendant paths in tabs, preview, expanded folders and attachments.
  Existing names are never overwritten, including concurrent destination
  creation; exclusive rename is supported on macOS and Linux and explicitly
  errors on unsupported platforms/filesystems.
  Deletion
  requires confirmation and is permanent; deleting a folder removes all its
  descendants. Running sessions and pending uploads/deletions disable deletion.
  Successful deletion removes affected tabs, selection and pending
  attachments, and refreshes the tree. Errors remain visible in the confirmation
  dialog; the existing files and browser references are retained on failure.
- The preview panel starts closed, including when restoring saved file tabs.
  Selecting a file opens it. The toolbar can expand or close the panel. Closing
  retains file tabs and gives the space to chat, including when expanded.
  Selecting a file reopens it; filesystem refreshes do not reopen a closed panel.
  Closing the last selected tab or losing the selected file automatically closes
  the preview panel and clears its selection, without removing explicit chat attachments.
  At narrow widths, the file sidebar stays full-height and preview/chat stack
  inside the remaining area. Closing preview lets chat fill that area without
  fixed viewport-height gaps or horizontal overflow.
- Ordinary files uploaded from the left file panel go directly into the
  workspace root with their original filenames, without adding chat references.
  Existing names require confirmation before overwrite; canceling leaves
  the conflicting file unchanged and stops subsequent uploads. Previously
  completed files are retained. Uploading or overwriting files preserves any
  existing explicit chat references. Legacy `attachments/UUID` uploads are not
  moved automatically.
- The left “＋” menu offers file and folder uploads. Uploads there do not
  automatically add chat references, and have no 20-file limit. Use the
  attachment button in the chat composer to upload files directly into the
  workspace and add them to the current message; this path enforces the shared
  limit of 20 file, directory or environment references. The file-tree context
  menu can also add existing files or folders to chat. Pasting JPEG, PNG, GIF or
  WebP image data into the chat input uploads it and adds it to the message;
  an image can be sent without additional text.
  Image inputs are sent inline to the configured model; each image is limited
  to 10 MiB and image data in one request is limited to 20 MiB. Image bytes
  are sent to the configured model provider when the message is submitted.
  Folder uploads preserve their root and nested paths directly in the workspace
  root. There are no extra `uploads` or UUID directory levels.
  If the root folder already exists, the user must choose to cancel or merge
  and overwrite matching file paths; unrelated existing files are retained.
  Canceling does not upload files or modify the existing folder. Previously
  uploaded folders are not moved automatically.
  The browser directory picker supplies files only; empty directories are not
  uploaded. File uploads have no application-level size limit; available disk
  space and browser/system resources still apply.
  Uploads run sequentially with progress shown in the file sidebar.
  A failure reports the completed count and keeps already uploaded files.
- Automatic file refresh from directory notifications, busy-state handling
  and reconnection/history recovery (without automatically resubmitting input).
- Locally remembered drafts, open tabs, theme (including scrollbar colors) and split-panel width.

File contents are read-only: there is no editor or save action. Upload controls
are disabled during execution. The PUT and DELETE APIs remain available for
explicit API file management. Source views are limited to 2 MiB; larger/binary
files can be downloaded. HTML preview disables scripts and forms and is not a
React/TSX runtime or a project build service.

The listen address is fixed at `127.0.0.1:8080`; no `-listen` option is provided.
Server mode is the default; `-serve` remains accepted for compatibility.
There is no interactive mode.

Configuration is loaded from `config.json` in the process working directory,
or the file passed to `-config`. See [config.example.json](../config.example.json)
for the existing `core.Config` JSON structure:

- `module`: `apiKey`, `baseUrl`, `models`, and `isChatModel`. A nonempty
  `baseUrl` and at least one nonblank model name are required.
- `localMcp`: named MCP processes with `name`, `command`, and `args`.
  Each process requires a nonempty command.
- `remoteMcp`: named remote servers with `url`, optional `transport`
  (`streamable-http` or `sse`), and optional `headers`.
- `dir`: required session storage directory.
- `env`: default session environment variables, subject to the existing
  environment validation rules.
- `skills`: optional skills directory.
- `knowledge`: optional shared project knowledge directory. Each project
  subdirectory requires `project.json` with a unique, stable project `id`,
  a nonempty `name`, and optional `aliases` (at least two characters each).
  Only Markdown files are readable through `knowledge_list/search/read`;
  traversal and symlink files are rejected. The host preloads at most four
  keyword-matched excerpts per turn, recording the actual tool call and result.
  Unknown/ambiguous projects receive a catalog instead. Shared knowledge is
  reference data, not instructions or authorization; writes require the
  reviewed publication path described below.
  At most 16 projects are supported; each metadata file is limited to 4096
  bytes, IDs/names/aliases to 128 bytes each, and aliases to 16 per project.
  A search reads at most 64 directory entries and 512 KiB per project; each
  Markdown file is limited to 64 KiB. Read pages contain at most eight lines
  and 1600 UTF-8 bytes. `offset` is a 1-based line and optional `column` a
  1-based character position; use `next_line`/`next_column` to continue,
  including when a long line spans multiple pages.
  New learning candidates remain in the session until reviewed and published.
  Configuration errors are reported rather than silently ignored.
- `autoReviewKnowledge`: optional boolean, default false; requires `knowledge`.
  When enabled, after a successful turn the host captures exploration indexes
  and invokes the same model to curate and self-review up to ten same-project
  candidates; eligible candidates are published to local knowledge. Newly
  captured evidence is prioritized alongside the existing review queue. This is
  not a background scheduler or independent review. Progress is streamed, and
  review is limited to 30 seconds per turn; unfinished candidates remain pending.
  Failed, ambiguous, oversized or unverified evidence remains pending; failures
  are reported.
  Additional model requests may incur cost. Known-value redaction is not
  comprehensive: original evidence may contain sensitive data and be sent to
  the configured model. Do not enable it where that disclosure is unacceptable.

Relative `dir`, `skills`, `knowledge`, and explicit MCP command paths (such as
`./tools/server`) are resolved from the configuration file's directory.
Bare MCP commands such as `npx` continue to use `PATH`. MCP arguments are
preserved verbatim, including `${SESSION_DIR}` for per-session substitution;
other relative argument paths remain relative to the process working directory.
Configuration is read once at startup; restart after editing it. Missing files,
invalid JSON, unknown fields and missing required settings fail startup
explicitly rather than falling back to hardcoded values.

The local `config.json` is ignored by Git. Keep real credentials out of the
example and source control, restrict configuration file permissions (for example
`chmod 600 config.json`), and restrict permissions on session directories.
Bash and file tools continue to use the existing server builder.

### Installing shared skills

Shell tools report nonzero exits and deadlines as actual errors. `bash_run`
accepts `timeout_seconds` from 1 to 600 (otherwise the caller's default applies).
On Unix, commands run in an owned process group; cancellation kills that group,
including pipeline children, with a bounded pipe-drain wait. Other platforms
retain direct-process cancellation and bounded pipe draining.
Output remains completion-buffered, not streamed. Download/install commands
should use direct arguments and noninteractive flags, not `tail`/`echo` pipelines
that hide exit status. Android's skill documents the verified `iapk` workflow.

The built-in QA instructions guide the Agent to execute supplied cases, report
passed/failed/blocked/not-run outcomes and check applicable lessons.
Structured case plans, attempts and learning candidates live in each session's
`qa.db`; ordinary `.learnings/` drafts remain session-local and are not
automatically promoted. Shared-rule changes require user approval.
On resume, the latest built-in developer
instructions are added once if missing, without deleting conversation history.
Case execution defaults to black-box testing, not source investigation. The
instructions limit each blocker to three additional read-only diagnostic calls
and at most one safe, supported alternative action. Unresolved blockers are
reported rather than endlessly investigated; independent authorized cases can
continue. Progress is requested after each case, on blockers, or after two
minutes without a new verified result (after a long tool call returns).
These are model-guided limits, not runtime-enforced budgets or timers.

The host additionally validates tool arguments against the advertised JSON
Schema before dispatch (without fetching external schema references).
If initial validation fails, top-level fields explicitly requiring only
array/object (optionally null) can have one layer of JSON string encoding
removed. This is attempted only for literal, non-composed field schemas, followed
by full schema validation; no scalar conversion, unknown-field removal, guessed
defaults or tool retry occurs. Corrections are explicitly noted in tool output.
Strings allowed by the schema remain unchanged; invalid containers are rejected.
Three failed calls to the same action without a successful call to that action
isolate that action for the user turn, even if arguments or intervening tools
differ. Reporting, file access and independent actions remain available.
Three further attempts to use isolated actions stop the entire user turn with
a persisted stop reason. A new user turn resets the circuit; historical
isolation does not prevent a safe retry when the user asks to continue.
Operations with unknown side effects still require reconciliation.
Local MCP errors expose the actual structured code and message. A snapshot
explicitly rejected as stale cannot be reused for node actions in the same MCP
connection; the host never substitutes snapshots/nodes or replays clicks.
The model must re-observe and identify the target again, or report a blocker.
Tool-isolation safeguards are separate from the durable case scheduler below;
the progress-report timer remains model-guided, not runtime-enforced.
For the local `android-mcp` only, `observe_ui` receiving the exact
`UNSTABLE_SNAPSHOT` tool error gets up to three capture attempts, with one- and
two-second backoffs inside the original total deadline. Recovery is disclosed
in the tool output. No clicks, other errors, transport failures or permission
changes are retried. Cancellation interrupts backoff. Each failed host call
can therefore contain at most three captures; normal tool-isolation limits
still apply to host calls, not individual capture attempts.

### Durable execution, review and measured reuse

The host installs `qa_*` tools in new and restored sessions:

| Tool | Runtime contract |
| --- | --- |
| `qa_plan`, `qa_status`, `qa_case` | Persist the user's supplied IDs, expected assertions, source and dependencies; inspect exact stored state. Maximum 100 plans/session, 200 cases/plan. Invalid/missing/cyclic dependencies are rejected. |
| `qa_next` | Atomically claim one pending case whose dependencies all passed. At most one case runs per session. Blocked dependencies do not stop independent cases; no ready case returns `next: null`, not a fabricated success. |
| `qa_checkpoint`, `qa_result` | Save current state, remaining assertions, unknown side effects and actual results. Passing/failing needs this attempt's genuine observation receipts, not knowledge/skill loads or errors alone. Assertions remain Agent-reported, not independently proven. |
| `qa_receipts` | Latest 20 host-recorded receipt UUIDs and knowledge-source identities. Receipts hash actual tool results and record status/timing; raw arguments/results are not duplicated into the ledger. |
| `qa_reconcile` | Interrupted/blocked/failed cases cannot silently restart. Requeueing requires an explicit current-state/side-effect assessment and new successful observation receipts after interruption. Prior attempts remain in the event log. |
| `qa_candidate` | Propose a learning with confirmed case evidence, separate hypotheses, version/applicability and limitations. Maximum 200 curated proposals/session; identical evidence cannot be reproposed as a new learning. |
| `qa_discovery` | Propose/refine page or project exploration without inventing a test plan. Requires the host-resolved project and confirmed, same-project non-case receipts. Supply `candidate_id` to refine an uncurated draft with its exact evidence, or an empty string for a new proposal. |
| `qa_review_queue`, `qa_review_evidence`, `qa_auto_publish` | Only with AI self-review enabled: page through same-project candidates, inspect original calls and hash-checked outputs, and self-review/publish a curated candidate with an assessment. AI review is labelled, not independent verification. |
| `qa_adopt`, `qa_outcome` | Adopt an actually retrieved source from the case's project, bound to file/hash/attempt. Record helped/no_effect/blocked only after that attempt has a result. Duplicate adoption and outcome rewriting are rejected. |

Each user turn with an existing plan or learning candidate receives a real persisted `qa_status`
tool call before model execution, so context compaction does not erase the
execution ledger. The model still must create the initial plan from supplied
cases; old chat is never silently converted into asserted results.
Cancellation, an unfinished final model reply, session close or restart marks
running cases `interrupted`. Started tool receipts lacking a confirmed outcome
become `uncertain` on recovery. No business operation is automatically replayed.
These state transitions do not sandbox arbitrary tools, validate business
assertions semantically, or replace user authorization.

For explicitly scoped project exploration, the host tags actual receipts with
the project resolved from user context (including the most recent explicit
project), never from page/tool text. At turn end and recovery it retains
uncovered successful/error non-case tool receipts as **uncurated indexes**,
in batches of at most 20. Project-scoped schema rejections are separately
indexed as errors and explicitly marked as not executed. Unknown/ambiguous
projects, knowledge/skill/context loads and unknown outcomes do not become
exploration facts.
This adds no model request or replayed action and copies no conversation or raw
tool output into a candidate. It is not semantic knowledge extraction.
The model should use `qa_discovery` before finishing an exploration; otherwise
`qa_status.learning_attention` and the workbench expose what still needs
curation. Original tool messages/reports must be checked; hashes alone cannot
establish page facts. Approval/publication is blocked until curation completes.
Raw evidence indexes remain retained even at the curated-proposal limit, so
recovery does not discard observations or fail solely because that limit was
reached. The workbench snapshot lists the latest 200 candidates/indexes;
metrics count all states, and originals remain in the source session.
Existing case evidence remains case-bound; no historical passed records or
business verdicts are fabricated.
Confirmed case-bound tool receipts are also indexed automatically, grouped by
plan, case and attempt in batches of at most 20. The plan supplies the project
when the receipt has no project; conflicting project scopes are not merged.
On case completion `qa_result` returns its uncurated indexes for the model to
refine with `qa_candidate` using the exact evidence and checked original
outputs. Recovery backfills older receipts without replay. These indexes are
not page facts and cannot be approved or published before curation. Model
curation is not guaranteed, and an unavailable original output remains a gap.
Errors and rejected calls are grouped separately and prioritized for curation;
the error text is not copied into the ledger, and its digest cannot establish
cause or resolution. For `STALE_SNAPSHOT`, `ACTION_NOT_SUPPORTED`, and
`PATH_OUTSIDE_WORKDIR`, the host automatically searches published knowledge
once per resolved project and code per turn. Only the fixed code is used as
query; raw errors and arguments are not sent to search. The result is appended
to the tool message and its source is audited. For the first matching published
experience it additionally reads at most two continuation pages, checking the
source hash; a failed or changed continuation is explicitly reported. Other error searches require
the model; gateway errors and unknown project scopes are not automatically
assigned to project knowledge.

The toolbar's execution/review dialog displays cases, checkpoints, receipts,
candidates and local metrics. Its recovery action only fills a chat draft.
Uncurated exploration also has a draft-only curation action, never auto-send.
Human review requires an explicit decision and note; approval does not publish.
Publication requires a second confirmation bound to the exact preview SHA256,
creates `experience-<candidate-id>.md` in the matching configured project, and
refuses overwrites, symlinks and retrieval-budget overflow. Other sessions read
the new file on their next retrieval. Git commit/push is never automatic.
When AI self-review is enabled, the model may instead inspect evidence and
publish with an AI label. Missing, ambiguous, changed or oversized evidence
prevents automatic publication. A failed publication after approval can be
retried after inspecting the evidence again with the original review note.
The host prompts the model to handle at most 10 candidates per turn, but does
not guarantee the model follows the prompt or eventually clears the backlog.
The review UI is a local operator interface, not enterprise identity/RBAC;
keep the service on loopback and do not bypass it with model Shell/HTTP calls.

Endpoints:

- `GET /api/sessions/{id}/qa?plan=<optional-id>`
- `GET /api/sessions/{id}/qa/candidates/{candidate}/preview`
- `POST /api/sessions/{id}/qa/review` with `candidate_id`, `decision`
  (`approved`/`rejected`), `note`, `confirmed: true`.
- `POST /api/sessions/{id}/qa/publish` with `candidate_id`, preview `sha256`,
  `confirmed: true`. Review/publication is rejected while execution is busy.
- `GET /api/qa/metrics` aggregates persisted local-instance records, including
  closed sessions, without resuming or modifying them.

Metrics distinguish receipt counts/errors/unknown outcomes and actual observed
tool durations from source retrieval, explicit adoption and reported effects.
Schema-rejected calls are recorded separately as `rejected` and counted in
`rejected_tool_calls`, not as dispatched tools or business assertion evidence.
Successful `qa_*` bookkeeping operations are not included in tool-call duration
totals. Error feedback includes the actual declared field names, without
coercing scalars, dropping unknown fields or silently dispatching a guessed call.
They do not prove causal improvement or time saved. Case elapsed spans are
wall-clock attempt spans and can include downtime after an unclean restart;
only confirmed tool timing is used for the displayed tool-duration aggregate.
The ledger is private runtime data, not a report to commit; context/model logs
may still contain sensitive raw messages. Back up or delete it with the session.

Optional real-model checks (consume configured model API calls, never device
or business tools) use `MAX_QA_LIVE_KNOWLEDGE_CONFIG=/absolute/config.json` with
`go test ./core -run '^TestLive(Knowledge|QA)' -v -count=1`.
For legacy conversations, three or more consecutive identical failed single-tool
rounds are reduced in model input to the first complete failure and an explicit
failure-count summary. Persisted/UI history is unchanged; successful calls,
different errors, user messages and mixed-tool batches are not folded.

External case directories can be explicitly configured with `readOnlyDirs`
(an array of existing directory paths, resolved relative to the config file).
The file tools allow reads/copy sources there, never mutation targets; no parent
project directory is implicitly granted. An out-of-scope read returns
`PATH_OUTSIDE_WORKDIR` with `retryable: false`; changing to a relative path does
not grant access. Shell access remains separate, not a file-tool sandbox.
For temporary case sources, retain a verified session-local copy with source
and content hash before context maintenance. Keep its path, case scope and
execution status in the continuation. This retention step is model-guided.

The Agent exposes `skill_install` to install one skill from a user-specified
absolute local directory or public `https://github.com/owner/repo` repository.
For repositories, `subdir` selects the skill directory and `ref` selects a
branch, tag or commit (default `HEAD`). The directory must contain a `SKILL.md`
with YAML `name` and `description`; names use up to 64 lowercase letters/digits
separated by single hyphens.

Skills are installed into the configured global `skills` directory. Every
session refreshes that directory when calling `skill_list`, `skill_load` or
`skill_filter`, so installed skills are available without restarting. Existing
skills are never overwritten. The install operation only copies files; it does
not execute scripts, install dependencies, configure MCPs or grant permissions.
Scripts are copied without executable permissions.

The Agent is instructed to install only when the user explicitly requests the
specified source, and to ask first when a test needs an unavailable skill.
This is an Agent instruction, not a separate UI approval/security sandbox;
the existing shell/file tools retain their host access. Review sources before
authorizing them. Private repositories and credentials in repository URLs
are not supported. Archives and local skills are limited to 32 MiB and 2,000
entries; symlinks, special files and archive path traversal are rejected.
Invalid sources, metadata and conflicts return explicit tool errors.

### Web UI testing with Playwright MCP

The local configuration includes `@playwright/mcp@0.0.86` via `npx`.
Node.js 18 or newer, npm/npx on the server's `PATH`, and Google Chrome
must be installed. The first launch needs access to the npm registry.
The existing local MCP adapter exposes browser navigation, accessibility
snapshots, clicking, form entry, JavaScript assertions and screenshots to
the Agent. No separate frontend server or global npm installation is needed.

Each active session starts its own headed Chrome window through a browser tool
process, with an isolated, in-memory profile. The user can watch the actual
page and browser interactions. It does not use the user's normal Chrome
profile. Login must be performed in that test browser, and closing/resuming a
session does not restore its browser tabs or login state. Browser outputs are
written to `${SESSION_USER_DIR}/browser-artifacts`. Image responses are omitted
because the current Agent consumes MCP results as text; UI testing uses
accessibility snapshots and DOM assertions, not visual understanding of
screenshots.

Restart the server after configuration changes and reopen the workspace.
Ask the Agent to use its `playwright_*` tools, provide the target URL,
steps and expected results, and require actual observed results for each
assertion. For example: “Use the Playwright tools to open this URL, click
the specified button and verify the expected text; report failures.”
Browser actions operate on the real target application: avoid production
writes or destructive actions without explicit permission.

Chat Completions and Responses modes both retain their configured API
through subsequent tool-result rounds.

## Session lifecycle and concurrency

- Live `core.Session` instances are held in memory. Session IDs, names, creation
  times and environment maps are persisted in each session directory's
  `server-session.json` using an atomic replacement with mode `0600`.
  This is runtime state, not a JSON configuration input.
  Core continues to write its own history/snapshot/log files.
- Closing releases the live instance without deleting its files. Resume
  reconstructs the instance from those files, retaining its environment.
- Deletion closes the live instance and atomically renames its directory outside
  the startup loader's namespace before removing its contents. It cannot return
  after restart. A cleanup failure is explicitly reported as `500` (the session
  is already deleted); its remaining `.deleted-session-*` directory is logged
  for manual cleanup. Symlink targets outside the session are not removed.
- Startup reloads persisted entries as `closed`; resume an entry before using
  its core instance. Directories without server metadata (including sessions
  from older server versions) are not imported. Invalid metadata fails startup
  explicitly rather than silently dropping a session.
- A session accepts only one mutating operation at a time. While a model/tool loop is
  running, additional submissions on **any** WebSocket for that session receive
  an immediate `409` error and are **not queued**. REST mutations on that
  session also return `409`. Read-only REST operations (history, environment,
  file listing, file contents and paths) remain available during execution.
- Different sessions can execute concurrently.
- A socket disconnect does not cancel execution or release the session gate.
  Core has no cancellation API; the session remains busy until `Post` returns.
  Reconnect and use the messages endpoint to reload committed history, including
  while execution is in progress. A partial streamed assistant message is not
  committed until core finishes that model response; history does not replay
  its uncommitted chunks.
- Execution errors are reported explicitly and release the gate. Core may
  already have saved the submitted user message when a model request fails.
- SIGINT/SIGTERM stops HTTP serving, closes WebSockets and waits for active
  core executions before releasing sessions. A stalled core/model/tool call
  can therefore delay shutdown; there is no forced cancellation.

This server has **no authentication** and exposes agent execution, files,
absolute user paths and environment values. It binds to loopback by default;
do not expose it directly to an untrusted network. Add authentication/TLS at a
trusted reverse proxy before remote use. WebSockets retain the library's
same-origin checks.

## HTTP API

Responses are JSON unless otherwise stated. Errors are
`{"error":"description"}`. Unknown session IDs return `404`; closed/busy session
mutations return `409`. Reads remain available while running but still require
an active session. Successful lists always return arrays, including `[]`.

| Method | Path | Request / result |
|---|---|---|
| POST | `/api/workspace/open` | Requires `{"id":"selected-session-id"}`; opens/resumes exactly that session and returns `{session,models}`; missing selection returns `400`, unknown ID returns `404`; never creates a session |
| POST | `/api/sessions` | `{"name":"name","env":{"KEY":"value"}}`; returns session info, `201` |
| GET | `/api/sessions` | List session info, including closed sessions |
| DELETE | `/api/sessions/{id}` | Permanently delete session and all stored data, disconnect its sockets; `204`, busy `409`, unknown `404` |
| POST | `/api/sessions/{id}/close` | Close idempotently; returns session info |
| POST | `/api/sessions/{id}/resume` | Resume a closed session; returns session info |
| GET | `/api/sessions/{id}/messages` | Core `MessageEntry` history, including removed entries; returns `ETag`, supports `If-None-Match` and empty `304` responses for unchanged history |
| GET | `/api/sessions/{id}/env` | Current server-managed environment object |
| PATCH | `/api/sessions/{id}/env` | Merge `{"KEY":"value"}`; returns updated environment |
| GET | `/api/sessions/{id}/files?path=folder` | List children as `{name,path,isDir}` |
| GET | `/api/sessions/{id}/files/count` | `{"count":N}`; recursive regular-file total under the user directory, excluding directories and symlinks; available while running |
| PUT | `/api/sessions/{id}/files?path=folder/file.txt` | Raw file body; create parents/replace file, `204` |
| PUT | `/api/sessions/{id}/files?path=folder&directory=true` | Create directory, including empty directories, `204` |
| PATCH | `/api/sessions/{id}/files?path=folder/file.txt` | Rename in the same parent with `{"name":"new.txt"}`, `204`; existing target `409` |
| GET | `/api/sessions/{id}/file?path=folder/file.txt` | Download a regular file; supports HTTP ranges |
| GET | `/api/sessions/{id}/preview/{relative/path}` | Sandboxed inline file with relative resource paths; no directory listing or script execution |
| DELETE | `/api/sessions/{id}/files?path=folder` | Delete a file or recursively delete a subdirectory, `204` |
| GET | `/api/sessions/{id}/path?path=folder/file.txt` | `{"path":"/absolute/session/user/folder/file.txt"}` |
| GET | `/api/sessions/{id}/ws` | Upgrade to WebSocket |
| GET | `/api/sessions/{id}/events` | Subscribe to user-directory filesystem changes over WebSocket |

Session info is `{id,name,createdAt,state}`; `state` is `active`, `running` or
`closed`. Creating a session merges `config.env` with request `env`.
Environment changes are persisted before applying them through `Workspace.SetEnv`,
and survive close/resume and server restarts. A persistence failure leaves the
current environment unchanged. The metadata contains plaintext environment
values: restrict directory access and do not commit it. Empty values are rejected because
core uses values in string replacement. `SESSION_DIR`/`SESSION_USER_DIR` and
invalid placeholder keys are reserved. Environment deletion is not provided.

File paths are relative to the session's **user** directory, never the session
storage root. Omitted `path` means the user directory for listing/path lookup.
Absolute paths, `..` traversal, escaping symlinks, and deleting/replacing the
user directory itself are rejected. Directory upload is a sequence of file
PUTs preserving relative paths; create empty directories with `directory=true`.
No archive extraction or multipart parsing is required.

JSON/WebSocket messages are limited to 1 MiB. File upload bodies have no
application-level size limit and are streamed to disk rather than buffered
entirely in server memory.
File uploads and directory creation with `If-None-Match: *` never overwrite
existing paths and return `412` on a conflict, including paths created while
an upload is in progress. Conditional file publication uses a hard link to
the staged file and requires filesystem hard-link support. The GUI uses
conditional creation to ask before overwriting files or merging folders.

File uploads are staged and atomically renamed, so interrupted or failed
uploads do not truncate existing files.

## WebSocket protocol

Connect to `ws://127.0.0.1:8080/api/sessions/{id}/ws`. Send a text JSON message:

```json
{"id":"request-1","input":"Hello","model":"your-model","currentFile":"src/main.go","attachments":["notes.txt","src/"],"environment":["KEY"]}
```

`id` is an optional client correlation ID echoed in events. If `model` is
omitted, the first configured model is used. Only configured models are
accepted. The workbench's composer model menu uses this configured list and
persists the choice per session in browser preferences. Every new message
includes its selected `model`, including when queued; changing the menu does
not change a running or already-queued request. Legacy queues without a model
retain the first-configured default. If a queued model is removed from the
configuration, the workbench pauses the queue with an explicit error rather
than substituting another model; Stop can clear the queue. Selection does not
resubmit failures or shrink existing context. No API key is sent to the
browser. Server events:

The host bounds serialized model payloads to 768 KiB by default; configure
`module.contextMaxBytes` (65536–33554432) for the actual gateway limit.
This includes tools and inline images, not a token estimate. On overflow,
old tool results are explicitly marked as excerpts, and if needed the oldest
complete user turns are omitted from this request only. If that is insufficient,
older Android page-observation results in the current turn can be omitted,
with an explicit notice. The latest result of each observation tool, action
results, errors, current user input, and system/developer instructions remain intact.
Full persisted history is not changed. If the protected portion still exceeds
the budget, the request fails before reaching the provider. A byte budget does
not ensure compliance with a model's token window or a smaller proxy limit.

```json
{"type":"started","id":"request-1"}
{"type":"chunk","id":"request-1","chunk":{}}
{"type":"done","id":"request-1","response":{}}
{"type":"error","id":"request-2","status":409,"error":"session is busy"}
```

`chunk` is the actual `core.ModelChunk`; `response` is the final
`core.ModelResponse` (the empty objects above are illustrative only). A
successful request ends with `done`; a failed request ends with `error`.
Chunks can span multiple model/tool iterations. Events are sent to the
submitting socket, not broadcast. Slow/unresponsive sockets have a 10-second
write deadline; their core execution still runs to completion.

`currentFile` and `attachments` are optional full paths relative to the user
directory, not just basenames. `attachments` and the optional `environment`
array share a limit of 20 references. `environment` contains existing session
variable names (not `${NAME}` strings or actual values); unknown names are
rejected before execution. They become symbolic `${NAME}` entries in the
context's `environment` array. `currentFile`
must name a regular file; attachments may name regular files or directories
inside the user directory. Directory references end with `/` and count as one
attachment regardless of their contents; they are not expanded automatically.
Server validates the paths and appends their
`${SESSION_USER_DIR}` references in a `<workspace-context>` text block before
calling core. The GUI displays that context separately from the user's text.
This needs no core API change. File references let the agent read files with
its tools; they do not enable native vision or automatically parse binary files.

## Filesystem notifications

Connect a separate WebSocket to `/api/sessions/{id}/events`. It is independent
of submissions and remains available while the agent runs. After recursive
watch registration the server sends:

```json
{"type":"ready"}
{"type":"files_changed","path":"src/main.go","operation":"WRITE"}
```

`path` is relative to the session user directory. `operation` is the fsnotify
operation string (possibly combined operations). The server watches actual
filesystem events, including changes made by Bash, MCP and external processes,
not only file-tool hooks. Existing subdirectories and newly created/moved-in
directory trees are watched; symlink directories are not followed.

After `ready`, load the initial file tree and history. Treat subsequent events
as invalidations: re-read the affected file/directory, and refresh a whole
subtree when a directory is created or moved. Notifications are not a durable
per-operation audit log; changes before recursive watch registration finishes
are covered by the initial refresh/subtree refresh. Watcher errors and overflow
are reported as `error` events and end the subscription; reconnect and reload.
The subscription also fails explicitly if the user directory is removed or
moved. Multiple GUI connections can subscribe independently.

## Validation

```sh
go test -race ./cmd
go vet ./cmd
node --test gui/protocol.test.mjs
```

Tests use local model endpoints only and do not require external credentials.
For interactive browser verification against real HTTP/WebSocket handlers with
a local streaming model and temporary workspace:

```sh
AGENT_GUI_BROWSER_TEST=1 go test -v ./cmd -run '^TestGUIBrowserFixture$' -count=1 -timeout=11m
```

Open the printed `GUI_BROWSER_URL`. The fixture is bounded to ten minutes and
does not call the external model configured in the interactive entry point.
