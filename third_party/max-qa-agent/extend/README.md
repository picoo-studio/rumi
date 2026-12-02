# 文件操作扩展

实现现有 [core.Tool](../core/tool_manager.go) 接口，命名空间为 `file`，通过构建钩子注册，无需修改核心工具接口。

本次按确认后的范围实现：

- `file.read`：UTF-8 文件分页和单层目录读取。
- `file.glob`：按文件路径模式发现文件。
- `file.grep`：按 Go/RE2 正则逐行检索文本，也用于查找符号的文本线索。
- `file.edit`：已有文件的局部字面替换。
- `file.write`：排他创建，或基于全文件哈希覆盖。
- `file.apply_patch`：多文件新增、更新、删除和移动。
- `file.stat`：元数据及可选全文件哈希。
- `file.mkdir`：创建目录及可选父目录。
- `file.remove`：删除单文件或空目录，不递归。
- `file.copy`：UTF-8 文本的字节保真复制。

`write` 还支持显式 append，`read` 支持 tail，`grep` 支持前后文。**没有 LSP、语义符号解析、权限流程、外部进程、图片/PDF 解析、二进制读写、formatter 或诊断集成。** 会话取消及释放钩子沿用当前宿主边界，不增加核心接口。每次调用自行打开和关闭根目录及文件；`Close` 等待在途文件操作结束，释放内存中的游标与重放缓存，事后观察回调不在等待范围内。

## 接入

[命令行入口](../cmd/main.go) 通过 `BuilderHook` 注册文件工具，新建和恢复会话均生效。当前入口显式使用各会话下的 `user` 目录，MCP 的 `test/work` 与文件工具根目录并不相同；初始化失败会记录错误并终止启动，正常退出时由 `Session.Close` 关闭工具。

构造时必须明确传入已经存在的 `workdir`，不能把它默认为进程当前目录。工具不会创建根目录。

`NewFileTool(workdir, readOnlyDirs...)` 还可接受零个或多个只读目录，不传时保持原有的 workdir 单根边界：

```go
files, err := extend.NewFileTool(
    "/absolute/session/user", // only writable root
    "/absolute/project",      // read-only reference root
    "/absolute/docs",         // another read-only reference root
)
```

workdir 和所有只读目录都必须已存在，配置无效会使整个构造失败，不会忽略错误继续启动。只读目录不能等于 workdir 或位于其内部；允许只读目录是 workdir 的父目录，此时 workdir 内仍可写。多个只读根可以嵌套，显式查询选择最具体的匹配根；该根被替换后直接拒绝，不回退到较宽的父根。这里的只读是工具权限，不会修改磁盘上的权限位。

```go
package example

import (
    "agent/core"
    "agent/extend"
)

func newSession(workdir, sessionStorage string, config core.Config) (*core.Session, error) {
    files, err := extend.NewFileTool(workdir)
    if err != nil {
        return nil, err
    }
    hook := func(tm *core.ToolManager, _ *core.PluginManager) {
        tm.AddTool(files.NameSpace(), files)
    }
    return core.NewSession(sessionStorage, config, hook), nil
}
```

恢复会话也可以把同样的 hook 传给 [ResumeSession](../core/session.go)。`sessionStorage` 是宿主的会话数据目录，工具操作根是显式传给构造函数的 `workdir`，两者不自动混用。

如果直接调用，使用不带命名空间的 action：

```go
result, err := files.Execute(
    "read",
    "call-001",
    `{"filePath":"src/main.go","offset":1,"limit":100}`,
    30*time.Second,
)
```

经 [ToolManager.Call](../core/tool_manager.go) 调用时，action 为 `file.read` 等完整名称。

独立使用时应 `defer files.Close()`；交给会话管理后由 `Session.Close` 关闭。`Close` 可重复、可并发调用，不删除持久文件；关闭后所有 `Execute` 调用返回 `TOOL_CLOSED`，不能复用已关闭实例。关闭会等待在途文件操作按原有 timeout 完成，不新增取消接口，也不保证中断阻塞中的系统调用。

## 文件操作观察钩子

宿主可在每个 `FileTool` 实例上独立注册五类事后通知，不改变构造函数、工具 Schema 或模型请求参数：

```go
files.SetHooks(extend.FileHooks{
    OnRead:   func(e extend.FileEvent) { log.Printf("read: %s", e.Path) },
    OnDelete: func(e extend.FileEvent) { log.Printf("delete: %s", e.Path) },
    OnModify: func(e extend.FileEvent) { log.Printf("modify: %s", e.Path) },
    OnMove:   func(e extend.FileEvent) { log.Printf("move: %s -> %s", e.Path, e.TargetPath) },
    OnCreate: func(e extend.FileEvent) { log.Printf("create: %s (directory=%t)", e.Path, e.IsDir) },
})
```

各字段可单独设置；`files.SetHooks(extend.FileHooks{})` 关闭后续调用的通知。设置和执行可并发，每次 `Execute` 入场时固定使用当时的整组钩子，执行中替换不会影响该次调用。

| 钩子 | 通知范围 |
| --- | --- |
| `OnRead` | read 的文本读取及目录分页；grep 实际读取过的每个文件（包括无匹配、空文件和提前停止的扫描）；stat 显式 includeHash 的源快照；copy 的源快照 |
| `OnCreate` | write/copy/补丁创建的新文件，mkdir 创建的目录，以及写入时实际补建的每一级父目录 |
| `OnModify` | write overwrite/append、edit、copy overwrite、补丁 update 的已提交替换；追加内容属于修改，不另设“增加”钩子 |
| `OnDelete` | remove 删除的文件或空目录，补丁 delete |
| `OnMove` | 补丁移动中，目标已创建且源已删除；可同时带内容更新，以 BeforeHash/AfterHash 区分 |

`FileEvent` 包含 `Operation`（`FileRead/FileDelete/FileModify/FileMove/FileCreate`）、`Action`、原始 `CallID`、`Path`、移动的 `TargetPath`、`IsDir`、`ReadOnly` 和可用的哈希。**事件路径统一为绝对路径**，根目录别名规范化，普通文件路径中的符号链接不解析；`OnMove` 的 Path 是源，TargetPath 是目标。读取快照的全文件 SHA256 在 `ContentHash`；变更前后哈希分别在 `BeforeHash`/`AfterHash`；流式读取、grep 和目录读取没有全文件哈希，不用片段哈希冒充。

通知语义：

- 观察的是通过本实例发生的业务读取和实际提交，不是请求意图、OS 文件监视器或系统调用审计。内部编辑/补丁/删除的校验读取、copy 目标校验、stat 普通元数据查询、glob 遍历和内部临时文件不通知。目录游标分页属于业务读取，即使使用已有目录快照也通知。
- 每次 read 最多通知一个目标；读取到快照或流式数据后即使后续编码/版本/偏移检查失败，仍可有 `OnRead`。grep 每个实际读取过的文件通知一次，未打开、被 include/二进制扩展名过滤的文件不通知；逐文件扫描问题仍以 grep 的 issues 为准。
- 全量预校验失败、不匹配或 NO_CHANGES 不虚报变更。已创建父目录但文件未提交，仅通知那些目录；目标已创建但移动源未删除，仅通知目标创建，不虚报移动；完整移动不重复发目标创建与源删除。移动新增的父目录仍单独通知。
- `CallEffect`、`ErrorCode`、`ErrorMessage` 是**整次工具调用**的最终结果，不是该事件是否发生的标记。调用部分失败或提交后的同步/清理失败，也会通知已经发生的操作。失败后的重试不承诺回滚。
- 相同 callID/参数的修改调用命中重放缓存时不再通知；业务查询重新执行则重新通知。并发重放可能在原调用的回调结束前拿到已缓存的文件操作结果。
- 回调按单次调用的事件顺序同步执行，发生在文件/根句柄关闭、修改门锁和生命周期锁释放、重放结果记录之后、`Execute` 返回之前。允许回调重新调用工具、替换钩子或 `Close`；应避免无条件触发同类操作导致递归。不同调用的回调可能并发，宿主自行保护共享状态，不承诺跨调用的通知全局顺序。
- 钩子只观察，不提供拒绝操作、回滚或回调错误返回。回调耗时不受工具 timeout 约束，宿主应保持简短；需要异步处理时由宿主自行排队并处理队列错误。回调不得 panic，panic 不会被吞掉，且此时磁盘操作与重放结果已经完成。
- `Close` 等待文件操作完成，不等待已脱离工具锁的回调；不会丢弃正在分发的调用快照，也不会因回调调用 Close 自锁。通知不是持久事件队列，不保证进程崩溃后的投递。

## workdir 与只读目录边界

所有工具的目标解析、元数据查询、文件读取、目录遍历、临时文件、创建、替换、删除及移动都通过 `os.Root` 完成。没有调用 Shell、rg、外部语言服务器或不受限的正文检索后端。

规则如下：

1. 相对路径始终针对 workdir，workdir 内绝对路径也保持支持；workdir 结果返回 `/` 分隔的相对路径。read/glob/grep/stat 和 copy 的源路径还允许显式传入白名单只读目录内的绝对路径，外部结果返回规范根下的绝对路径，可直接用于下次查询。glob/grep 默认只搜索 workdir，不自动合并或扫描所有只读目录。
2. 拒绝词法逃逸、NUL 和无效路径，不展开 `~`、环境变量或 Shell 表达式。
3. 构造时解析每个根本身的符号链接，保存原始根路径与真实根路径，两者都可用于显式绝对路径，兼容 macOS `/var`、`/private/var` 这样的根别名。之后不对任意用户路径执行不受限的 `EvalSymlinks`；根别名后续指向别处不会自动追加授权。
4. 每次调用核实 workdir 身份；根被替换后返回 `WORKDIR_CHANGED`。访问额外只读根时再核实所选根身份，被替换后返回 `READ_ONLY_ROOT_CHANGED`，不自动切换到新目录。只读根的身份检查与打开/关闭均按单次调用执行，不长期占用文件句柄。
5. read 可以读取所选根内的相对符号链接，但不能通过链接逃出该根，即使链接目标属于另一个已授权根。`os.Root` 拒绝绝对符号链接，即使它看起来指向根内。跨根读取应显式使用目标绝对路径。
6. glob/grep 的遍历不跟随符号链接；显式传入的搜索根也不能是符号链接。
7. 修改路径的任何一层都不能是符号链接。Unix 上拒绝修改多硬链接文件，避免别名语义与外部链接影响。
8. 仅处理普通文件和目录，不读取设备、FIFO、socket 等特殊文件。
9. 临时文件在目标父目录内创建；清理前核实文件仍归当前调用所有。不递归删除目录，不跨根移动。
10. 显式路径必须使用目录条目实际存储的拼写。在大小写不敏感的文件系统上，大小写或其他拼写别名返回 `PATH_CASE_MISMATCH`，Data 中的 `actualPath` 指出首个有差异的路径段；逐段纠正后重试。glob/grep 的路径模式始终大小写敏感，grep 的 `caseInsensitive` 只影响正文正则。
11. write/edit/mkdir/remove、copy 目标以及补丁内的全部源/目标和 expectedHashes 路径仍必须在 workdir。对已授权只读绝对路径的修改返回 `READ_ONLY_PATH`、effect=none；未授权路径仍返回 `PATH_OUTSIDE_WORKDIR`。补丁先全量预校验，因此混入只读路径时连前面的合法操作也不会执行。

写入隔离边界是整个 workdir，不是输入字符串的首级目录。`a/../b.txt` 清理后仍在 workdir 内，因此允许；`../reference/file.txt` 不会自动切换到额外只读根，应使用已授权的绝对路径。需要更小的作用范围时，应单独构造以该目录为根的 FileTool。授权以完整目录段为边界，不会因为路径名字具有相同前缀就放行兄弟目录。

例如，查询参考目录并将文件复制进 workdir：

```json
{"filePath":"/absolute/project/README.md"}
```

```json
{"pattern":"**/*.go","path":"/absolute/project"}
```

```json
{"pattern":"LoadConfig","path":"/absolute/project","include":"**/*.go"}
```

```json
{"filePath":"/absolute/project/README.md","includeHash":true}
```

```json
{"sourcePath":"/absolute/project/README.md","targetPath":"reference/README.md"}
```

`Functions()` 的查询字段和 copy 源字段会包含配置后的只读目录绝对路径，供 Agent 发现可用范围；不会把这些目录写入修改目标的 Schema。宿主需要在构造调用中明确传入实际白名单，本次不自动授权任何本机目录，也不修改命令行入口的默认授权。

支持具有可靠 `os.Root` 实现的平台；明确拒绝 JS 和 Plan 9。当前测试在 macOS 上运行，其他平台没有因此被宣称完成运行时认证。

这些保证针对宿主进程通过本工具执行的路径操作，**不是 OS 沙箱**。`os.Root` 不隔离挂载点；本实现也不承诺对抗其它进程移动整个目录树、修改挂载，或提供跨进程原子 CAS。源检查与最终替换之间仍存在外部编辑器的竞争窗口。

## 输入与返回规则

所有参数必须是单个 JSON object。运行时拒绝未知字段、重复字段、null、数字字符串、缺少必填项及超限输入，不能只依赖模型的 Schema 校验。

成功返回 JSON 字符串。失败同时返回该错误的 JSON 字符串和 `*extend.ToolError`：

```json
{
  "code": "FILE_CHANGED",
  "message": "Source bytes or file identity changed before commit.",
  "effect": "none"
}
```

`ToolError.Error()` 包含完整错误及部分操作回执，因此现有执行循环即使把结果替换为 `"error: " + err.Error()`，也不会丢失已应用操作。

副作用状态：

| effect | 含义 |
| --- | --- |
| `none` | 未确认发生文件内容或目录结构修改 |
| `applied` | 请求的文件内容变更已提交，仍可能有同步等后续错误 |
| `partial` | 部分文件、移动步骤或目录创建已发生 |
| `unknown` | 无法可靠确认结果，不应直接重放 |

调用方应先用 `errors.As` 识别 `*extend.ToolError`，而不是解析日志猜测成功。错误的 Data 中可以包含文件提交状态或整个补丁回执。

修改错误回执中的 `data.effect` 与顶层 effect 一致：none 不会在内层变成 applied；partial 会保留已创建目录等事实；提交后的同步错误仍保留 applied/committed=true，不假装撤销。`operation` 描述请求种类，不是成功标记。`committed=false` 时 bytes/afterHash 描述准备的候选内容，不证明它已经落盘，调用方必须结合 effect/committed 判断。

## 工具说明

### read

```json
{"filePath":"src/main.go","offset":1,"limit":100}
```

- `filePath` 必填；offset 是从 1 开始的文本行号或目录条目序号；limit 默认 2,000，允许 1～2,000。
- 使用前一页的 `nextCursor` 继续时，不得同时传 offset：

```json
{"filePath":"src/main.go","cursor":"宿主返回的不透明令牌","limit":100}
```

- 文本结果的 `content` 是不带人为行号的原文片段；`startLine`、`returnedLines`、`startsMidLine`、`endsMidLine` 描述位置。
- 每页 JSON 不超过 50 KiB，最多涉及 2,000 个逻辑行，单行每页最多 2,000 个 Unicode code point。长行的未返回部分可以通过游标继续，不跳过余段。
- 保留正文 LF/CRLF；剥离显示正文开头的 UTF-8 BOM，但全文件哈希包含 BOM。末尾没有换行的行不会丢失。
- `contentHashScope=file`、`fileBytes` 和 `bomSkipped` 明确区分原始文件与显示页。`hashState=verified` 只表示完整原始文件已核验，不表示哈希等于 `SHA256(content)`。修改时直接使用返回的 `contentHash`；不能对分页正文重新计算 expectedHash。
- 空文件首屏有效；`a\n` 有一个内容行，`a\n\n` 有两个内容行。越界 offset 明确失败。
- 不超过 20 MiB 的文件完整核验 SHA256；更大文件 `contentHash=null`、`hashState=notComputed`，不会用页哈希冒充全文件哈希。
- 小文件的 UTF-8 校验覆盖整个文件；大文件只对实际解码的范围作保证。不能从合法前缀推断整个大文件编码有效。
- offset 定位最多扫描 64 MiB。到限返回 `READ_SCAN_LIMIT` 及已核实的续读游标，不伪造 EOF。
- 文件游标绑定所选根、路径、目标身份、版本、字节位置与行号；文件变化后拒绝续读。不同根下即使相对路径相同，也不能复用文本或目录游标。大文件仅使用身份/大小/mtime/模式核验，不承诺文件系统快照。
- 目录只列当前层，按 directory/file/symlink/other 分组，再按名称字节排序。续页读取原始枚举快照，不混入后来新增的名字。
- 目录条目包含 `size`（字节）、`modifiedAt`（UTC RFC3339）和 `mode`（八进制权限位）；这些元数据也保存在原始分页快照中。
- 单目录最多 100,000 项。实例最多缓存 128 个游标和合计 100,000 个目录条目引用，保留 10 分钟；额度耗尽会淘汰较旧游标，失效后明确报错。
- 二进制、非法 UTF-8、图片与 PDF 明确失败。文件正文不会自动变成宿主指令。

读取末尾两行：

```json
{"filePath":"logs/run.log","tail":2}
```

tail 允许 1～2,000，与 offset/cursor 互斥；不改变 limit 的分页上限。返回真实行号，不将末尾换行后的虚拟空行计入内容行。长行和后续页使用返回的 cursor 继续，不再传 tail。为给出准确行号，最多扫描 64 MiB，超限返回 `READ_SCAN_LIMIT`，不伪造结果。

### glob

```json
{"pattern":"**/*.{go,mod}","path":"src","limit":100,"includeHidden":false}
```

- pattern 必填，相对于 path 匹配；path 默认 workdir，必须为目录。
- `*`、`?` 和字符组不跨目录；独立段 `**` 匹配零层或多层目录；支持简单 `{a,b}`，不支持嵌套和空候选。
- 普通路径段匹配复用标准库 `path.Match`；字符组支持 `[^...]` 否定和标准转义，不承诺 Shell/rg 全部语法。
- 默认返回 100 个，允许 1～1,000；查到第 limit+1 个才报告 `match_limit`。恰好 limit 个不猜测还有结果。
- 返回普通文件，不返回或跟随链接。名称排序的深度优先遍历，不按 mtime 或相关度排序。
- 默认排除隐藏路径；includeHidden=true 才包括。`.git` 始终排除，不实现 `.gitignore`。
- 默认最多 10 秒、100,000 个条目、128 层目录。单目录枚举也有界，不为判断结果上限先无界读取整个目录。
- 路径过滤和资源预算之外的受阻目录通过 issues/issueCount 和 complete=false 表达，不伪装成完整空结果。

### grep

```json
{"pattern":"\\bLoadConfig\\b","path":"src","include":"**/*.go","limit":100}
```

- pattern 必填，使用 Go/RE2 语法，不支持 PCRE 回溯引用/前后查找，不跨行。
- path 可以是目录或单文件。单文件严格绑定该文件，include 不匹配时不会转而搜索兄弟文件。
- include 的语义与 glob 相同，相对于搜索根（单文件时为其父目录）。`*.txt` 仅匹配该层，`**/*.txt` 才匹配所有深度；过滤掉所有文件仍是合法的完整零结果。可选 `caseInsensitive`、`includeHidden` 均默认 false。
- `candidateFiles` 是进入 include 判断的普通文件数，`filteredFiles` 是被 include 排除的数量，`scannedFiles` 是成功打开进行正文扫描的文件数（不保证整文件扫描完成）。结合 `scannedBytes`、issues 和 complete 区分“没有搜索对象”与“搜过但没有正文命中”；空文件也计入 scannedFiles。
- 一条结果是一个匹配行；同一行出现三次仍计一条。位置从 1 开始，结果标记 `source=text`，不是语义引用。
- 返回至多 100 个匹配行，允许 1～1,000；结果包含完整性及停止原因，不把 count 当全项目总数。
- 完整行参与匹配，预览最多 2,000 个 Unicode code point。命中在行尾也不会因为预览未显示它而漏掉该行。
- 单行处理上限 1 MiB，不受默认 Scanner 64 KiB 限制；默认最多 15 秒、扫描 128 MiB，并共用 glob 的遍历额度。
- 识别到的二进制作为文本搜索域外对象记录。非法编码、超长行或不可读文件使结果不完整，并记录原因。
- issues 最多保留 128 条明细，issueCount 保留总数。JSON 最多 1 MiB，超过时减少返回匹配并明确标记 `result_limit`。

前后文：

```json
{"pattern":"LoadConfig","path":"src","include":"**/*.go","beforeContext":2,"afterContext":3}
```

beforeContext/afterContext 各允许 0～20，默认 0。每个 match 的 `before`/`after` 是带 `line`、`text`、`lineTruncated` 的预览数组，不计入 count；相邻命中的上下文可重叠。每行预览仍最多 2,000 个 Unicode code point，总 JSON 仍不超过 1 MiB。因预算、超时等提前停止而未收齐后文时标记 `contextTruncated=true`；自然 EOF 的较短后文不算截断。limit 只限制匹配项，必要时继续读取以补足已返回项的后文。

### edit

```json
{
  "filePath":"src/main.go",
  "oldString":"old",
  "newString":"new",
  "replaceAll":false,
  "matchMode":"exact"
}
```

- 只修改已有 UTF-8 文件；oldString 非空，newString 可为空，二者不能相同。字符串不是正则，`$1` 没有特殊含义。
- 默认 exact；换行适配后按字面匹配，映射回原文字节跨度，保留未修改区域的原始换行。
- 单次替换必须唯一，包括重叠起点。`aaa` 中查找 `aa` 有歧义；replaceAll=true 则按从左到右的非重叠规则替换一次。
- 可选 expectedHash 是包含 BOM、原始换行及末尾换行的全文件 SHA256，提供时必须一致。
- safe 必须显式选择。顺序为精确、逐行 trim、块锚点、空白归一、公共缩进、白名单转义、边界 trim、上下文比例。
- 空白归一只容忍同一行内的 tab/空格类差异，保留输入中的换行边界，不再把单行与多行互相匹配。块锚点等其他显式 safe 策略仍按下面的上下文规则执行；需要严格字面匹配时保持默认 exact。
- 空 oldString 返回 `INVALID_ARGUMENTS`，新旧相同返回 `NO_CHANGES`，不再混用两种错误。
- 多个合格但不同的跨度拒绝；replaceAll 也只能替换同一确定候选文本的重复出现，不替换所有“看起来相似”的块。
- 块锚点相似阈值为 0.65，上下文有效行相同比例至少 0.5；同时约束行跨度和字符膨胀。阈值不是语义正确性的证明。
- 匹配最多 5 秒、10,000 个候选、1,000,000 个编辑距离单元；safe 最多 100,000 个源换行。超限失败，不降低阈值继续改。
- 返回 replacements、matchStrategy、beforeHash、afterHash；不会声称执行过编译或诊断。

### write

```json
{"filePath":"generated/result.txt","content":"hello\n","mode":"create"}
```

```json
{"filePath":"existing.txt","content":"replacement\n","mode":"overwrite","expectedHash":"完整源文件的64位小写SHA256"}
```

- 默认 create，目标存在即失败；overwrite/append 要求目标存在且提供正确的完整哈希。
- 不在 create/overwrite/append 之间自动回退。空正文合法，未知编码或二进制正文不合法。
- 保留原 BOM；正文换行以输入为准。覆盖保留普通权限位，可执行文件不会意外失去执行位。
- 父目录创建列入回执；后续失败不声称“完全没有副作用”。

```json
{"filePath":"logs/run.log","content":"next\r\n","mode":"append","expectedHash":"完整源文件的64位小写SHA256"}
```

append 将输入字节原样放到原文件末尾，不自动加分隔符，不剥离追加内容中的 BOM，不创建缺失文件。沿用全文件快照、大小限制和同目录原子替换，不是无哈希的流式日志写入；原文件与结果均最多 20 MiB。返回 `operation=appended`，相同 callID 的重放不会再次追加。

### apply_patch

```json
{"patchText":"*** Begin Patch\n*** Add File: new.txt\n+hello\n*** End Patch\n"}
```

专用补丁格式：

```text
*** Begin Patch
*** Update File: config.txt
@@
-mode=old
+mode=new
*** Update File: legacy.txt
*** Move to: current.txt
*** Delete File: obsolete.txt
*** End Patch
```

- Add 每行以 `+` 开头；无正文创建空文件。Update 中空格保留上下文，`-` 删除，`+` 新增。空上下文行必须包含一个空格，新增空行写为 `+`，删除空行写为 `-`；裸空行会给出对应修正提示。
- `@@ literalContext` 是定位用字面行，不是正则或标准 unified diff 行号。先定位该行，再从其下一行开始寻找 hunk；不要把同一锚点再次作为 hunk 首行。无需锚点时直接用 `@@`。
- **兼容性变化**：只有 `+` 行的纯新增 hunk 不再猜测位置：有 `@@ literalContext` 时紧跟该锚点插入；没有锚点时必须显式带 `*** End of File` 才能追加。无锚点、无原文上下文、无 EOF 标记返回 `PATCH_CONTEXT_NOT_FOUND`，包括空文件；不再沿用以前静默追加 EOF 的行为。需要插到文件开头或其他位置时提供未修改的上下文行，普通追加也可以使用 write 的 append 模式。
- 可选 `*** End of File` 是硬 EOF 锚点；不能在尾部匹配失败后转而修改文件中间。
- 纯新增同时声明字面锚点和 EOF 时，该锚点必须正好是最后一行；不满足则失败，不将插入重定位到文件末尾。新增行沿用插入点邻接区域的换行，BOM 和未修改行的原始换行不变。
- `*** Move to:` 必须使用完整字面前缀，从第 1 列开始，不能写成裸 `Move to:` 或加前导缩进。它必须紧跟 `*** Update File:`、位于所有 `@@` 之前，可以与正文更新组合，也可以单独移动；纯移动应省略所有 `@@` hunk，保持原始字节。目标必须不存在。不支持独立的 `Move File`/`Moved File` 头。
- 拒绝空补丁、未知语法、重复/祖先冲突路径、大小写折叠后冲突路径、越界路径及歧义上下文。
- 全量预演并复查所有源后，按顺序提交。hunk 定位按精确、尾空白、两端空白、白名单标点归一逐级处理，每层要求唯一。
- update/add 的行式正文以换行结束；给原本没有末尾换行的文件补换行会成为实际变更。混合换行的未修改行保持原结束符。
- 单次最多 100 个源/目标路径，move 的两端分别计数；源快照和候选合计最多 20 MiB。
- hunk 匹配最多 100,000 个源换行、1,000,000 次行比较；不复制无限制的近似匹配。
- **不是多文件事务。** 失败立即停止，错误回执含 applied、failedOperation、remaining。
- Move 先排他发布完整目标，再复核并删除源；目标成功而源删除失败时保留两份内容，明确报告子步骤状态，不假装回滚。

可选 `expectedHashes` 启用调用方的乐观并发保护：

```json
{
  "patchText":"*** Begin Patch\n*** Update File: config.txt\n@@\n-mode=old\n+mode=new\n*** End Patch",
  "expectedHashes":{"config.txt":"完整源文件的64位小写SHA256"}
}
```

提供该对象时，必须且只能覆盖所有 update/delete/move 的源路径；不得包含 add 路径或 move 目标。路径支持与其他工具相同的根内绝对/相对形式，重复 JSON key、归一后重复路径、未知源路径和无效哈希均失败。所有哈希在任何落盘操作前检查，任一不一致返回 `FILE_CHANGED` 且 effect=none。不提供该参数时保持原有行为，仍复查准备阶段之后的源版本，但不保证准备阶段之前的调用方视图。

### stat / mkdir / remove / copy

```json
{"filePath":"src/main.go","includeHash":true}
```

`stat` 返回 `path/type/size/modifiedAt/mode/contentHash/hashState/contentHashScope`。默认不读取正文，hashState=notRequested；includeHash=true 对最多 20 MiB 的普通文件计算完整原始字节哈希（不受 UTF-8 编码限制）。不跟随最终符号链接；目录、链接和特殊文件不能请求哈希。

```json
{"path":"generated/nested","parents":true}
```

`mkdir` 默认创建缺失父目录，目标存在报 `FILE_EXISTS`，parents=false 时要求父目录存在。不接受符号链接路径，不能以 workdir 本身为目标。回执列出 createdDirectories；中途失败时如已创建部分父目录，明确报告 partial。

```json
{"path":"generated/nested"}
```

`remove` 删除一个空目录或单个普通文件，不递归、不清理其父目录，不允许删除 workdir、符号链接或多硬链接文件。文件必须提供 expectedHash，可先用 stat(includeHash=true) 获取；目录不能提供哈希。非空目录返回 `DIRECTORY_NOT_EMPTY`，不会删除任何子项。普通文件的删除只核验字节，不要求 UTF-8。

```json
{"sourcePath":"src/main.go","targetPath":"backup/main.go","expectedHash":"可选的完整源文件SHA256"}
```

`copy` 只复制 UTF-8 文本普通文件，BOM/CRLF 原样保留。源可来自 workdir 或白名单只读目录，目标必须在 workdir；不会删除、移动或修改只读源。默认 mode=create，目标存在即失败；mode=overwrite 要求目标存在且提供 targetExpectedHash。expectedHash 始终约束源，targetExpectedHash 约束覆盖目标；源、目标各自在所属根内复查。父目录创建进入回执，不支持目录、二进制复制或链接别名。新文件权限为 0644，覆盖时保留目标权限，不复制源 ACL、所有者或扩展属性。

## 写入一致性与限制

edit/write/apply_patch/mkdir/remove/copy 共用进程内修改入口，即使来自不同 FileTool 实例，也不会互相并行提交。调用时可以等待该入口，但等待受传入 timeout 限制。互斥本身不定义依赖调用的顺序，调用方仍应等待依赖操作的结果；read/stat/glob/grep 不持有修改入口，不提供跨调用快照。

替换使用同目录临时文件，完整写入并同步后 rename；排他创建使用准备文件的原子硬链接发布，避免先检查、再覆盖。硬链接发布不受支持的文件系统会明确失败，不悄悄退回有竞态的覆盖写入。

正文修改每次提交前重新读取并核对源字节、身份与版本。全文件操作最多 20 MiB；edit/write/apply_patch/copy 的现有文件和新内容都必须是支持的 UTF-8 文本。stat 哈希和 remove 文件删除只核验原始字节。不保留原 inode，不提供 ACL、扩展属性、所有者等完整元数据复制保证；覆盖仅保留普通权限位与 BOM。

单文件可见性与崩溃持久性仍取决于底层文件系统；目录同步失败等提交后错误会保留已提交事实。文件系统调用本身不一定可中断，timeout 主要在锁等待、扫描和写入检查点生效，不承诺硬实时中断所有磁盘 I/O。

非空 callID 对修改调用启用实例内重放保护：缓存最近 256 个完成/进行中的调用，以 action 和**原始参数字符串字节**识别重复。相同 ID、不同参数报冲突。空 ID 不启用；实例重建、进程重启或缓存淘汰后不提供持久 exactly-once 保证。

## 验证

定向运行，不需要修改模块清单或安装新依赖：

```bash
go test -mod=readonly ./extend
go test -mod=readonly -race -cover ./extend
go vet -mod=readonly ./extend
go build -mod=readonly ./...
```

测试只操作各自的临时目录，不调用真实模型或外部 MCP，不修改会话实测材料：

- [file_tool_test.go](./file_tool_test.go)：参数校验、大小写别名、根内路径、符号/硬链接、描述符、并发追加与重放。
- [mutation_test.go](./mutation_test.go)：CR/LF/CRLF/BOM 字节保真、哈希冲突、追加大小限制、执行权限、safe 换行边界与既有 exact/replaceAll 行为。
- [read_test.go](./read_test.go)：长行 UTF-8/JSON 分页无损及页大小、BOM/全文件哈希、tail、游标身份、目录元数据快照、大文件哈希阈值与非法编码。
- [patch_test.go](./patch_test.go)：多源哈希全量预校验、参数别名与重复 key、改名加修改、上下文/EOF、语法修正提示与提交阶段部分失败。
- [search_test.go](./search_test.go)：扫描统计、include 相对根语义、前后文/相邻命中/limit、JSON 输出预算、非法文件撤销命中及原有搜索过滤。
- [operations_test.go](./operations_test.go)：建目录、空目录与文件删除护栏、stat 哈希及复制覆盖冲突。
- [roots_test.go](./roots_test.go)：只读白名单构造、别名/重叠根、四种查询与绝对返回路径、复制到 workdir、所有写路径拒绝、游标跨根隔离、链接/词法越界、根替换和输出预算。
- [lifecycle_test.go](./lifecycle_test.go)：新增修改操作共用入口、重放、游标/调用缓存上限、关闭清理与根替换拒绝。
- [resources_unix_test.go](./resources_unix_test.go)：特殊文件拒绝，以及十种工具和额外只读根在不主动 GC 时的描述符有界检查。

这些是有界负载的本机回归检查，不是跨平台运行时认证，也不证明 core、外部 MCP 或真实模型连接没有资源泄漏。本轮不修改执行循环或其他 core 实现。

本说明以当前实现的实际契约为准；LSP、权限、媒体、格式化和持久化调用台账不属于当前交付。

宿主侧后续改造记录见 [Core 后续改造事项](./CORE-CHANGES.md)，区分会话取消需求、可选增强与当前无需修改的接口。
